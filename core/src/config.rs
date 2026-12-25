use crate::run_spec::{Field, RunSpec};
use serde_json::{Value, json};
use std::{
    env, fs,
    path::{Path, PathBuf},
};

pub fn paths(explicit: Option<&str>) -> Vec<PathBuf> {
    let home = env::var("HOME").unwrap_or_else(|_| ".".into());
    let config_home = env::var("XDG_CONFIG_HOME").unwrap_or_else(|_| format!("{home}/.config"));
    let mut paths = vec![PathBuf::from(config_home).join("hbridge/config.json")];
    if let Some(path) = explicit
        .map(str::to_owned)
        .or_else(|| env::var("HBRIDGE_CONFIG").ok())
    {
        paths.push(absolute(Path::new("."), &path));
    }
    paths
}

pub fn absolute(base: &Path, path: &str) -> PathBuf {
    let path = Path::new(path);
    let joined = if path.is_absolute() {
        path.to_owned()
    } else {
        base.join(path)
    };
    let joined = if joined.is_absolute() {
        joined
    } else {
        env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(joined)
    };
    let mut normalized = PathBuf::new();
    for part in joined.components() {
        match part {
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            std::path::Component::CurDir => {}
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

pub fn load(paths: &[PathBuf], required: &[PathBuf]) -> Result<Value, String> {
    let mut config = json!({"defaults":{},"profiles":{}});
    let mut sources = vec![];
    for path in paths {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && !required.contains(path) => {
                continue;
            }
            Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
        };
        let data: Value = serde_json::from_str(&text)
            .map_err(|e| format!("{}: invalid JSON: {e}", path.display()))?;
        let object = data.as_object().ok_or("config must be a JSON object")?;
        for key in object.keys() {
            if !["defaults", "profiles", "$schema"].contains(&key.as_str()) {
                return Err(format!("unknown config key {key}"));
            }
        }
        let base = path.parent().unwrap_or(Path::new("."));
        if let Some(defaults) = data.get("defaults") {
            merge(&mut config["defaults"], &profile(defaults, base)?);
        }
        if let Some(profiles) = data.get("profiles") {
            for (name, value) in profiles.as_object().ok_or("profiles must be an object")? {
                if config["profiles"].get(name).is_none() {
                    config["profiles"][name] = json!({});
                }
                merge(&mut config["profiles"][name], &profile(value, base)?);
            }
        }
        sources.push(path.to_string_lossy().to_string());
    }
    Ok(json!({"config":config,"sources":sources}))
}

fn profile(value: &Value, base: &Path) -> Result<Value, String> {
    let obj = value.as_object().ok_or("profile must be an object")?;
    for key in obj.keys() {
        let is_default = Field::parse(key).is_some_and(|field| field != Field::Prompt);
        if key != "description" && !is_default {
            return Err(format!("unknown profile key {key}"));
        }
    }
    // Validate partial profiles with neutral values for required fields. Schema file paths are resolved later.
    let mut check = json!({"harness":"codex","prompt":"profile validation"});
    merge(&mut check, value);
    check.as_object_mut().unwrap().remove("description");
    if check["schema"].is_string() {
        check.as_object_mut().unwrap().remove("schema");
    }
    if check.get("resume").is_some() {
        check.as_object_mut().unwrap().remove("ephemeral");
    }
    RunSpec::decode(&check)?;
    if let Some(schema) = value.get("schema") {
        if !schema.is_string() && !schema.is_object() {
            return Err("schema must be a JSON object or file path".into());
        }
    }
    if let Some(description) = value.get("description") {
        if !description.is_string() {
            return Err("description must be a string".into());
        }
    }
    let mut out = value.clone();
    for field in [Field::Cwd, Field::AddDirs, Field::Images] {
        if let Some(paths) = out.get_mut(field.as_str()) {
            resolve_paths(paths, base);
        }
    }
    if let Some(mounts) = out.pointer_mut("/sandbox/mounts") {
        resolve_paths(mounts, base);
    }
    if let Some(bin) = out.get_mut(Field::Bin.as_str()) {
        // A plain name is looked up in PATH instead.
        if bin.as_str().is_some_and(|bin| bin.contains('/')) {
            resolve_paths(bin, base);
        }
    }
    if let Some(source) = out["schema"].as_str() {
        if !source.trim_start().starts_with('{') {
            out["schema"] = json!(absolute(base, source).to_string_lossy());
        }
    }
    Ok(out)
}

/// Makes a path, or each path in a list, absolute. Relative ones start at `base`.
fn resolve_paths(value: &mut Value, base: &Path) {
    match value {
        Value::String(path) => *path = absolute(base, path).to_string_lossy().into_owned(),
        Value::Array(paths) => paths.iter_mut().for_each(|path| resolve_paths(path, base)),
        _ => {}
    }
}

pub fn merge(base: &mut Value, over: &Value) {
    if let Some(object) = over.as_object() {
        for (key, value) in object {
            if key == "env" && base[key].is_object() && value.is_object() {
                let target = base[key].as_object_mut().unwrap();
                target.extend(value.as_object().unwrap().clone());
            } else {
                base[key] = value.clone();
            }
        }
    }
}

pub fn schema(source: &str) -> Result<Value, String> {
    let text = if source.trim_start().starts_with('{') {
        source.to_owned()
    } else {
        fs::read_to_string(source).map_err(|e| format!("cannot read schema {source}: {e}"))?
    };
    let value: Value =
        serde_json::from_str(&text).map_err(|e| format!("schema is not valid JSON: {e}"))?;
    if !value.is_object() {
        return Err("schema must be a JSON object".into());
    }
    Ok(value)
}

pub fn resolve(config: &Value, name: Option<&str>, overrides: &Value) -> Result<Value, String> {
    let spec = layer(config, name, overrides)?;
    RunSpec::decode(&spec)?;
    Ok(spec)
}

/// Combines defaults, a profile, and overrides into a RunSpec that has not been validated yet.
pub fn layer(config: &Value, name: Option<&str>, overrides: &Value) -> Result<Value, String> {
    let mut out = config["defaults"].clone();
    if !out.is_object() {
        out = json!({});
    }
    if let Some(name) = name {
        let profile = config["profiles"]
            .get(name)
            .ok_or_else(|| format!("unknown profile {name}"))?;
        merge(&mut out, profile);
    }
    merge(&mut out, overrides);
    out.as_object_mut().unwrap().remove("description");
    if let Some(source) = out["schema"].as_str() {
        out["schema"] = schema(source)?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn layers_environment_and_resolves_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.json");
        fs::write(&path,r#"{"defaults":{"harness":"codex","env":{"A":"1","B":"1"}},"profiles":{"review":{"cwd":"repo","env":{"B":"2"}}}}"#).unwrap();
        let data = load(&[path], &[]).unwrap();
        let spec = resolve(
            &data["config"],
            Some("review"),
            &json!({"prompt":"review","env":{"C":"3"}}),
        )
        .unwrap();
        assert_eq!(spec["env"], json!({"A":"1","B":"2","C":"3"}));
        assert_eq!(
            spec["cwd"],
            tmp.path().join("repo").to_string_lossy().as_ref()
        );
    }
    #[test]
    fn profile_images_resolve_against_their_config_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.json");
        fs::write(
            &path,
            r#"{"profiles":{"look":{"harness":"codex","images":["pics/a.png","/shared/b.jpg"]}}}"#,
        )
        .unwrap();
        let data = load(&[path], &[]).unwrap();
        let spec = resolve(&data["config"], Some("look"), &json!({"prompt":"look"})).unwrap();
        let relative = tmp.path().join("pics/a.png");
        assert_eq!(
            spec["images"],
            json!([relative.to_string_lossy(), "/shared/b.jpg"])
        );
    }
    #[test]
    fn explicit_missing_and_unknown_keys_fail() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("missing");
        assert!(load(std::slice::from_ref(&path), std::slice::from_ref(&path)).is_err());
        fs::write(&path, r#"{"defaults":{"permisson":"full"}}"#).unwrap();
        assert!(load(&[path], &[]).is_err());
    }
}
