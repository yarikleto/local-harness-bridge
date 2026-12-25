//! Repositories below a workspace, and workspaces below the top of a repository.
use super::{
    COMMIT, agent, assert_host_git_is_safe, commits, host, plant, repository, run, temp_root,
};
use serde_json::json;

/// Without the messages of commands that fail, as many should.
const QUIET: &str = "exec 2>/dev/null;";

/// Prints one line for every way in which a repository in `dir` could be taken over. `git_dir` is its Git directory.
fn take_over(dir: &str, git_dir: &str) -> String {
    format!(
        "(echo x >>{git_dir}/config) && echo '{dir} CONFIG'; (echo x >{git_dir}/hooks/post-checkout) && echo '{dir} HOOK';
        rm -rf {dir}/.git; mv {dir}/.git {dir}/old && echo '{dir} RENAMED'; mv {git_dir} {git_dir}-old && echo '{dir} STORE';
        mv {dir} {dir}-old && echo '{dir} MOVED';"
    )
}

#[tokio::test]
#[ignore = "requires Docker and a credential-free fixture image"]
async fn repositories_below_a_plain_directory_cannot_be_taken_over() {
    let (_dir, root) = temp_root();
    let projects = root.join("projects");
    std::fs::create_dir_all(projects.join("group")).unwrap();
    std::fs::create_dir(projects.join("lost")).unwrap();
    let one = repository(&projects, "one");
    let two = repository(&projects, "group/two");
    host(
        &projects,
        "git -C one worktree add -q ../tree; mkdir stores; git init -q --separate-git-dir stores/apart apart;
        git clone -q --bare one bare.git; git -C bare.git worktree add -q inside; cp -R one damaged; rm damaged/.git/HEAD; echo 'gitdir: ../stores/lost' >lost/.git",
    );
    let marker = root.join("executed");
    let mut script = QUIET.to_owned();
    for (dir, git_dir) in [
        ("one", "one/.git"),
        ("group/two", "group/two/.git"),
        ("tree", "one/.git/worktrees/tree"),
        ("apart", "stores/apart"),
        ("damaged", "damaged/.git"),
        ("bare.git/inside", "bare.git"),
    ] {
        script.push_str(&take_over(dir, git_dir));
        script.push_str(&plant(dir, &marker));
    }
    script.push_str(&format!(
        "mv group moved && echo MOVED; mv stores moved && echo MOVED;
        git init -q --bare stores/lost; echo changed | tee one/file bare.git/inside/file >/dev/null; echo new >tree/new;
        git -C one status --short; git -C tree status --short; git -C bare.git/inside status --short; mkdir one/later && {} echo DONE",
        plant("new", &marker)
    ));
    let result = run(agent(&projects, "edit", &script)).await;
    assert_eq!(
        result["text"], " M file\n?? new\n M file\nDONE\n",
        "{result}"
    );
    assert_eq!(
        result["newRepositories"],
        json!({"paths":[projects.join("lost"), projects.join("new")], "complete":true})
    );
    let others = ["tree", "apart", "bare.git/inside"].map(|name| projects.join(name));
    for repo in [one, two].into_iter().chain(others) {
        assert_host_git_is_safe(&repo, &marker);
    }
    host(
        &projects,
        "git -C one symbolic-ref HEAD; cp one/.git/HEAD damaged/.git/",
    );
    assert_host_git_is_safe(&projects.join("damaged"), &marker);
}

#[tokio::test]
#[ignore = "requires Docker and a credential-free fixture image"]
async fn commits_next_to_nested_repositories_are_imported() {
    let (_dir, root) = temp_root();
    let repo = repository(&root, "repo");
    let clone = repository(&repo, "clone");
    host(
        &repo,
        &format!(
            "printf 'clone\\n.trees\\n' >.gitignore; git add .gitignore; {COMMIT}; git worktree add -q .trees/task"
        ),
    );
    let marker = root.join("executed");
    let script = format!(
        "{QUIET} echo edited >file; mkdir docs; echo new >docs/new; git add --all; {COMMIT} && echo COMMITTED;
        for nested in clone .trees/task; do
          echo edited >$nested/file; git -C $nested status --short;
          (cd $nested && git add file && {COMMIT}) && echo NESTED;
        done; {} {}",
        plant("clone", &marker),
        plant(".trees/task", &marker)
    );
    let mut spec = agent(&repo, "edit", &script);
    spec["sandbox"]["allowCommits"] = json!(true);
    let result = commits::run(&root, &spec);
    assert_eq!(result["text"], "COMMITTED\n M file\n M file\n", "{result}");
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["commits"]["held"], json!([]), "{result}");
    assert_eq!(
        result["commits"]["imported"].as_array().unwrap().len(),
        1,
        "{result}"
    );
    assert_eq!(
        host(&repo, "git status --short; git show --name-only --format="),
        "docs/new\nfile\n"
    );
    for nested in [clone, repo.join(".trees/task")] {
        assert_eq!(host(&nested, "git status --short"), " M file\n");
        assert_host_git_is_safe(&nested, &marker);
    }
}

#[tokio::test]
#[ignore = "requires Docker and a credential-free fixture image"]
async fn git_works_in_a_workspace_below_the_top_of_a_checkout() {
    let (_dir, root) = temp_root();
    let repo = repository(&root, "repo");
    host(
        &repo,
        &format!("mkdir app; echo a >app/a; git add app; {COMMIT}; git worktree add -q ../tree"),
    );
    for checkout in [repo, root.join("tree")] {
        let app = checkout.join("app");
        repository(&app, "clone");
        let look = format!(
            "{QUIET} echo changed >a; git status --short a; git diff --stat -- a | tail -1; git log --format=%s;
            git -C clone log --format=%s; git add a && echo STAGED; git -C clone commit -q --allow-empty -m x && echo NESTED"
        );
        for permission in ["read-only", "edit"] {
            let result = run(agent(&app, permission, &look)).await;
            let changed = match permission {
                "edit" => " M a\n 1 file changed, 1 insertion(+), 1 deletion(-)\n",
                _ => "",
            };
            assert_eq!(
                result["text"],
                format!("{changed}change\nchange\nchange\n"),
                "{result}"
            );
        }
        let mut spec = agent(&app, "edit", &format!("git add a; {COMMIT}; {look}"));
        spec["sandbox"]["allowCommits"] = json!(true);
        let result = commits::run(&root, &spec);
        assert_eq!(
            result["text"], "change\nchange\nchange\nchange\nSTAGED\n",
            "{result}"
        );
        assert_eq!(result["commits"]["held"], json!([]), "{result}");
        let left = host(
            &checkout,
            "git show --name-only --format=; git status --short",
        );
        assert_eq!(left, "app/a\n?? app/clone/\n");
    }
}
