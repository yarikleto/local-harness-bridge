//! The whole path except for the containers: the "agent" and the export script run on the host, with the private
//! directory as `GIT_DIR`. `tests/docker.rs` covers the containers.
use super::host_git::HostGit;
use super::*;
use std::fs;
use std::process::Command;

const LIMITS: TransferLimits = TransferLimits {
    time: Duration::from_secs(60),
    bytes: 1 << 20,
};

/// Needs quoting in a shell.
const SESSIONS: &str = r#"it's "$HOME" \ sessions"#;

struct Repository {
    dir: tempfile::TempDir,
    root: PathBuf,
}

fn sh(directory: &Path, script: &str, env: &[(&str, &Path)]) -> String {
    let output = Command::new("sh")
        .args(["-e", "-c", script])
        .current_dir(directory)
        // The developer's identity, signing, and hooks must not matter.
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .envs(env.iter().copied())
        .output()
        .unwrap();
    assert!(output.status.success(), "{script}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

impl Repository {
    fn empty(format: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("repo");
        fs::create_dir(&root).unwrap();
        let repository = Self { dir, root };
        repository.host(&format!(
            "git init -q -b main --object-format={format};
            git config user.name t; git config user.email t@example.invalid"
        ));
        repository
    }

    /// Has the committed files `one`, `two`, `three`, and `dir/four`.
    fn new() -> Self {
        let repository = Self::empty("sha1");
        repository.host(
            "mkdir dir; for f in one two three dir/four; do echo $f >$f; done; git add .; git commit -q -m base",
        );
        repository
    }

    fn host(&self, script: &str) -> String {
        sh(&self.root, script, &[])
    }

    fn checkout(&self) -> Checkout {
        Checkout {
            root: self.root.clone(),
            common: self.root.join(".git"),
            git_dir: self.root.join(".git"),
            visible: None,
            protected: Vec::new(),
        }
    }

    async fn prepare(&self, checkout: Checkout) -> Result<CommitSession, String> {
        let parent = self.dir.path().join(SESSIONS);
        let mut session =
            CommitSession::prepare(&parent, &checkout, &DockerOptions::default()).await?;
        // There is no container that shows the objects at another path.
        let objects = session.baseline.objects.iter();
        let objects: String = objects.map(|o| format!("{}\n", o.display())).collect();
        fs::write(session.private().join("objects/info/alternates"), objects).unwrap();
        session.directory.hand_over();
        Ok(session)
    }

    async fn session(&self) -> CommitSession {
        self.prepare(self.checkout()).await.unwrap()
    }

    /// Everything that Git shows about the user's side.
    fn state(&self) -> String {
        self.host("git for-each-ref; git symbolic-ref -q HEAD || git rev-parse HEAD; cat .git/config; git ls-files --stage; ls .git/hooks")
    }

    async fn run(&self, agent: &str) -> Value {
        let session = self.session().await;
        session.agent(agent);
        session.import().await.unwrap()
    }
}

impl CommitSession {
    fn agent(&self, script: &str) {
        let private = self.private();
        let env = [
            ("GIT_DIR", private.as_path()),
            ("GIT_WORK_TREE", &self.baseline.root),
        ];
        sh(&self.baseline.root, script, &env);
    }

    async fn import(&self) -> Result<Value, String> {
        let importer = self.importer();
        let exported = self.export(Part::Refs).await?;
        let mut report = Report::default();
        importer
            .apply(importer.decide(exported).await?, &mut report)
            .await?;
        importer
            .keep_dropped(self.export(Part::Dropped).await?)
            .await?;
        Ok(report.into_json().unwrap_or_default())
    }

    fn importer(&self) -> Importer<'_> {
        self.try_importer().unwrap()
    }

    fn try_importer(&self) -> Result<Importer<'_>, String> {
        Importer::new(&self.id, &self.baseline, self.directory.path(), LIMITS.time)
    }

    async fn export(&self, part: Part) -> Result<export::Exported, String> {
        let mut export = tokio::process::Command::new("sh");
        export
            .args(["-c", export::SCRIPT, "hbridge"])
            .arg(self.private())
            .arg(self.directory.path().join(private_dir::REFS))
            .arg(part.name());
        export::receive(export, self, part, LIMITS.bytes).await
    }
}

/// The only held ref, where it is kept, and the reason.
fn held_ref(commits: &Value) -> (&str, &str, &str) {
    let held = commits["held"].as_array().unwrap();
    assert_eq!(held.len(), 1, "{commits}");
    let text = |name: &str| held[0][name].as_str().unwrap();
    (text("ref"), text("keptAs"), text("reason"))
}

#[tokio::test]
async fn commits_reach_the_branch_and_other_changes_stay_as_they_were() {
    let repository = Repository::new();
    repository
        .host("git pack-refs --all; echo staged >three; git add three; echo unstaged >dir/four");
    let base = repository.host("git rev-parse HEAD");
    let commits = repository
        .run(
            "echo ONE >one; rm two; echo five >five; git add five; git commit -q -m change one two five;
            git branch topic; echo ONCE >one; git commit -q -m second one",
        )
        .await;
    assert_eq!(
        repository.host("git status --short"),
        " M dir/four\nM  three\n"
    );
    assert_eq!(repository.host("git show main:one"), "ONCE\n");
    assert_eq!(repository.host("git rev-parse main~2"), base);
    assert_eq!(
        repository.host("git rev-parse topic"),
        repository.host("git rev-parse main~1")
    );
    assert_eq!(commits["held"], json!([]));
    let [main, topic] = &commits["imported"].as_array().unwrap()[..] else {
        panic!("{commits}");
    };
    assert_eq!(main["ref"], "refs/heads/main");
    assert_eq!(main["previous"], base.trim());
    assert_eq!(main["newCommits"], 2);
    assert_eq!(main["repository"], json!(repository.root));
    assert_eq!(
        (&topic["ref"], topic.get("previous")),
        (&json!("refs/heads/topic"), None)
    );
    repository.host("git fsck --strict");
}

#[tokio::test]
async fn staged_content_that_the_agent_replaced_keeps_the_branch_and_index() {
    let repository = Repository::new();
    let session = repository.session().await;
    repository.host("echo mine >one; git add one");
    let index = fs::read(repository.root.join(".git/index")).unwrap();
    session.agent("echo theirs >one; git commit -q -m change one");
    let commits = session.import().await.unwrap();
    let (name, kept_as, reason) = held_ref(&commits);
    assert_eq!(name, "refs/heads/main");
    assert!(reason.contains("your index"), "{reason}");
    assert_eq!(fs::read(repository.root.join(".git/index")).unwrap(), index);
    assert_eq!(repository.host("git rev-list --count main"), "1\n");
    assert_eq!(
        repository.host(&format!("git show {kept_as}:one")),
        "theirs\n"
    );
}

#[tokio::test]
async fn staged_changes_that_the_agent_committed_are_clean_afterwards() {
    let repository = Repository::new();
    repository.host("echo mine >one; git add one");
    repository.run("git commit -q -m staged").await;
    assert_eq!(repository.host("git status --short"), "");
    assert_eq!(repository.host("git show main:one"), "mine\n");
}

#[tokio::test]
async fn existing_refs_are_never_overwritten() {
    let repository = Repository::new();
    repository.host("git branch other; git tag v1; git commit -q --allow-empty -m second");
    let before = repository.host("git for-each-ref refs/heads refs/tags");
    let commits = repository
        .run(
            "git commit -q --amend --allow-empty -m rewritten; git branch -q -f other main; git tag -f v1 main >/dev/null;
            git tag v2; echo x >one; git stash -q",
        )
        .await;
    assert_eq!(
        repository.host("git for-each-ref refs/heads refs/tags"),
        before
    );
    assert_eq!(commits["imported"], json!([]));
    let reasons: Vec<_> = commits["held"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            (
                entry["ref"].as_str().unwrap(),
                entry["reason"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        reasons,
        [
            ("refs/heads/main", "it is not a fast-forward"),
            (
                "refs/heads/other",
                "only the checked-out branch and new branches are updated"
            ),
            ("refs/tags/v1", "tags are not imported"),
            ("refs/tags/v2", "tags are not imported"),
            (
                "stash@{0}",
                "stash entries are not imported; it may contain changes that you had not committed"
            ),
        ]
    );
    assert_eq!(repository.host("git stash list"), "");
    for entry in commits["held"].as_array().unwrap() {
        let kept = repository.host(&format!(
            "git rev-parse {}",
            entry["keptAs"].as_str().unwrap()
        ));
        assert_eq!(kept.trim(), entry["commit"]);
    }
}

#[tokio::test]
async fn every_stash_entry_is_kept_and_can_be_applied() {
    let repository = Repository::new();
    repository.host("echo mine >one; echo new >untracked; echo staged >two; git add two");
    let commits = repository
        .run(
            "git stash -q -u; echo theirs >three; git commit -q -m change three; echo later >three; git stash -q",
        )
        .await;
    let held: Vec<_> = commits["held"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            (
                entry["ref"].as_str().unwrap(),
                entry["keptAs"].as_str().unwrap(),
            )
        })
        .collect();
    let [("stash@{0}", newest), ("stash@{1}", oldest)] = held[..] else {
        panic!("{commits}");
    };
    assert!(
        newest.ends_with("/stash-0") && oldest.ends_with("/stash-1"),
        "{commits}"
    );
    assert_eq!(
        repository.host(&format!("git show {newest}:three")),
        "later\n"
    );
    // What was staged when the run started has stayed so.
    assert_eq!(repository.host("git diff --cached --name-only"), "two\n");
    repository.host(&format!("git reset -q --hard; git stash apply -q {oldest}"));
    assert_eq!(
        repository.host("cat one untracked two three"),
        "mine\nnew\nstaged\ntheirs\n"
    );

    // Without its log, a stash is only its newest entry. The other one counts as dropped.
    let repository = Repository::new();
    let commits = repository
        .run("echo 1 >one; git stash -q; echo 2 >one; git stash -q; rm -r \"$GIT_DIR/logs\"")
        .await;
    let (name, kept_as, _) = held_ref(&commits);
    assert_eq!(name, "stash@{0}");
    assert_eq!(repository.host(&format!("git show {kept_as}:one")), "2\n");
    assert_eq!(repository.host("git show refs/hbridge/dropped:one"), "1\n");
}

#[tokio::test]
async fn dropped_commits_stay_in_the_log_of_one_ref() {
    let repository = Repository::new();
    repository.host("echo mine >one; git config core.logAllRefUpdates false");
    let session = repository.session().await;
    session.agent(
        "git commit -q -a -m wrong; git reset -q --hard HEAD~1;
        echo stashed >two; git stash -q; git stash drop -q;
        echo first >three; git commit -q -a -m first; echo second >three; git commit -q -a --amend -m second",
    );
    let commits = session.import().await.unwrap();
    assert_eq!(commits["held"], json!([]), "{commits}");
    assert_eq!(commits["imported"][0]["newCommits"], 1, "{commits}");
    let log = "git log -g --format=%s refs/hbridge/dropped | cut -d: -f1 | LC_ALL=C sort";
    assert_eq!(repository.host(log), "WIP on main\nfirst\nwrong\n");
    let mine = "for n in 0 1 2; do git show refs/hbridge/dropped@{$n}:one; done | sort -u";
    assert_eq!(repository.host(mine), "mine\none\n");
    repository.host("git gc -q; git fsck --strict");
    assert_eq!(repository.host(log), "WIP on main\nfirst\nwrong\n");

    // Another run adds to the log, and nothing dropped means nothing added.
    repository
        .run("echo x >three; git commit -q -a -m third; git reset -q --hard HEAD~1")
        .await;
    repository.run("git checkout -q --detach main").await;
    assert_eq!(repository.host(log), "WIP on main\nfirst\nthird\nwrong\n");
}

#[tokio::test]
async fn deleted_refs_and_other_settings_of_the_agent_have_no_effect() {
    let repository = Repository::new();
    repository.host("git branch other; git tag v1");
    let before = repository.state();
    let commits = repository
        .run(
            "git branch -q -D other; git tag -d v1 >/dev/null; git config core.fsmonitor false; git config alias.x '!true';
            mkdir -p \"$GIT_DIR/hooks\"; echo exit >\"$GIT_DIR/hooks/post-commit\"; git update-ref refs/remotes/origin/x main",
        )
        .await;
    assert_eq!(commits, Value::Null);
    assert_eq!(repository.state(), before);
}

#[tokio::test]
async fn work_on_the_host_during_the_run_wins() {
    let repository = Repository::new();
    let session = repository.session().await;
    session.agent("git commit -q --allow-empty -m theirs; git branch new");
    repository.host("git commit -q --allow-empty -m mine; git branch new");
    let before = repository.host("git for-each-ref refs/heads");
    let commits = session.import().await.unwrap();
    assert_eq!(repository.host("git for-each-ref refs/heads"), before);
    let reasons = commits["held"].to_string();
    assert!(reasons.contains("moved in your repository"), "{reasons}");
    assert!(reasons.contains("clashes with refs/heads/new"), "{reasons}");

    let session = repository.session().await;
    session.agent("git commit -q --allow-empty -m theirs");
    repository.host("git switch -q new");
    let commits = session.import().await.unwrap();
    assert!(
        held_ref(&commits)
            .2
            .contains("another branch was checked out")
    );
}

#[tokio::test]
async fn a_branch_switched_during_the_verification_is_noticed() {
    let repository = Repository::new();
    let session = repository.session().await;
    session.agent("echo x >one; git commit -q -m change one");
    let importer = session.importer();
    let exported = session.export(Part::Refs).await.unwrap();
    let decided = importer.decide(exported).await.unwrap();
    repository.host("git stash -q; git switch -q -c elsewhere");
    let mut report = Report::default();
    importer.apply(decided, &mut report).await.unwrap();
    let commits = report.into_json().unwrap();
    assert!(
        held_ref(&commits)
            .2
            .contains("another branch was checked out")
    );
    assert_eq!(
        repository.host("git status --short; git rev-list --count main"),
        "1\n"
    );
}

#[tokio::test]
async fn an_import_killed_between_the_index_and_the_branch_can_be_repeated() {
    let repository = Repository::new();
    repository.host("echo staged >three; git add three; git config core.filesRefLockTimeout 60000");
    let session = repository.session().await;
    session.agent("echo x >one; git commit -q -m change one; rm two; git commit -q -m remove two");
    // Git waits for this lock, and the import ends in the meantime.
    let lock = repository.root.join(".git/refs/heads/main.lock");
    fs::write(&lock, "").unwrap();
    let index_has_changed = async {
        while !repository
            .host("git diff --cached --name-only")
            .contains("one")
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::select! {
        _ = session.import() => panic!("the branch moved although it was locked"),
        () = index_has_changed => {}
    }
    // Nothing looks deleted or undone: the agent's changes are staged.
    assert_eq!(
        repository.host("git status --short; git rev-list --count main"),
        "M  one\nM  three\nD  two\n1\n"
    );
    fs::remove_file(&lock).unwrap();
    let commits = session.import().await.unwrap();
    assert_eq!(commits["imported"][0]["newCommits"], 2, "{commits}");
    assert_eq!(
        repository.host("git status --short; git rev-list --count main"),
        "M  three\n3\n"
    );
}

#[tokio::test]
async fn a_branch_that_cannot_move_leaves_the_index_as_it_was() {
    let repository = Repository::new();
    repository.host("echo staged >three; git add three");
    let index = repository.host("git ls-files --stage; git status --short");
    let session = repository.session().await;
    session.agent("echo x >one; git commit -q -m change one; git checkout -q main~1 one");
    fs::write(repository.root.join(".git/refs/heads/main.lock"), "").unwrap();
    let commits = session.import().await.unwrap();
    assert!(held_ref(&commits).2.contains("main.lock"), "{commits}");
    repository.host("git checkout-index -f one");
    assert_eq!(
        repository.host("git ls-files --stage; git status --short"),
        index
    );
}

#[tokio::test]
async fn new_submodules_never_reach_a_branch() {
    let gitlink =
        "git update-index --add --cacheinfo 160000,1111111111111111111111111111111111111111,nested";
    for (agent, reason) in [
        (
            format!("{gitlink}; git commit -q -m add"),
            "adds the submodule nested",
        ),
        // Gone in the last commit, but still in the history.
        (
            format!(
                "{gitlink}; git commit -q -m add; git rm -q --cached nested; git commit -q -m remove"
            ),
            "adds the submodule nested",
        ),
        (
            "touch .gitmodules; git add .gitmodules; git commit -q -m x".into(),
            "changes .gitmodules",
        ),
    ] {
        let repository = Repository::new();
        let index = repository.host("git ls-files --stage");
        let commits = repository.run(&agent).await;
        assert!(held_ref(&commits).2.contains(reason), "{commits}");
        assert_eq!(repository.host("git ls-files --stage"), index);
        // The same commits again, which the first run left below `refs/hbridge/`.
        let commits = repository
            .run(&format!("git switch -q -c new; {agent}"))
            .await;
        assert_eq!(held_ref(&commits).0, "refs/heads/new");
        assert_eq!(
            repository.host("git branch --format='%(refname:short)'"),
            "main\n"
        );
    }
}

#[tokio::test]
async fn a_fast_forward_to_an_existing_branch_is_checked_too() {
    let repository = Repository::new();
    repository.host(
        "git switch -q -c other; git update-index --add --cacheinfo 160000,1111111111111111111111111111111111111111,nested;
        git commit -q -m add; git switch -q main 2>/dev/null",
    );
    let commits = repository
        .run("git merge -q --ff-only other >/dev/null")
        .await;
    assert!(
        held_ref(&commits).2.contains("adds the submodule nested"),
        "{commits}"
    );
}

#[tokio::test]
async fn repositories_without_commits_and_with_sha256_work() {
    for format in ["sha1", "sha256"] {
        let repository = Repository::empty(format);
        repository.host("echo staged >staged; git add staged; echo later >later");
        let commits = repository
            .run("git commit -q -m first; git branch copy")
            .await;
        assert_eq!(
            commits["imported"].as_array().unwrap().len(),
            2,
            "{commits}"
        );
        assert_eq!(repository.host("git status --short"), "?? later\n");
        assert_eq!(repository.host("git log --format=%s"), "first\n");
        let commits = repository
            .run("git add later; git commit -q -m second")
            .await;
        assert_eq!(commits["held"], json!([]), "{commits}");
        assert_eq!(repository.host("git status --short"), "");
        repository.host("git fsck --strict");
    }
}

#[tokio::test]
async fn a_detached_head_stays_and_its_commits_are_kept() {
    let repository = Repository::new();
    repository.host("git checkout -q --detach");
    let head = repository.host("git rev-parse HEAD");
    let commits = repository
        .run("git commit -q --allow-empty -m detached")
        .await;
    let (name, kept_as, _) = held_ref(&commits);
    assert_eq!(name, "HEAD");
    assert_eq!(repository.host("git rev-parse HEAD"), head);
    assert_eq!(
        repository.host(&format!("git log -1 --format=%s {kept_as}")),
        "detached\n"
    );
    // Looking at an existing commit is not work that could be lost.
    let repository = Repository::new();
    assert_eq!(
        repository.run("git checkout -q --detach").await,
        Value::Null
    );
}

#[tokio::test]
async fn shallow_clones_and_borrowed_objects_work() {
    let source = Repository::new();
    source.host("git commit -q --allow-empty -m second");
    let path = source.root.display();
    for (clone, history) in [
        (format!("git clone -q --depth 1 'file://{path}'"), "2\n"),
        (format!("git clone -q --shared '{path}'"), "3\n"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        sh(dir.path(), &format!("{clone} clone"), &[]);
        let root = dir.path().canonicalize().unwrap().join("clone");
        let repository = Repository { dir, root };
        repository.host("git config user.name t; git config user.email t@example.invalid");
        let commits = repository
            .run("echo x >one; git commit -q -a -m change")
            .await;
        assert_eq!(commits["held"], json!([]), "{clone}: {commits}");
        assert_eq!(repository.host("git rev-list --count HEAD"), history);
        assert_eq!(repository.host("git status --short"), "", "{clone}");
    }
}

#[tokio::test]
async fn states_that_cannot_be_transferred_are_refused() {
    let repository = Repository::new();
    let refusal = async |repository: &Repository| {
        let refused = repository.prepare(repository.checkout()).await;
        let sessions = repository.dir.path().join(SESSIONS);
        assert_eq!(fs::read_dir(sessions).unwrap().count(), 0);
        refused.err().unwrap()
    };
    repository.host(
        "git switch -q -c side; git commit -q --allow-empty -m side; git switch -q main;
        git commit -q --allow-empty -m main; git merge -q --no-commit --no-ff side >/dev/null 2>&1",
    );
    assert!(refusal(&repository).await.contains("MERGE_HEAD"));
    repository.host("git merge --abort; git config remote.origin.promisor true");
    assert!(refusal(&repository).await.contains("partial clone"));
    repository.host("git config --unset remote.origin.promisor; mkdir ../elsewhere; git config core.worktree ../../elsewhere");
    let mut checkout = repository.checkout();
    checkout.root = repository.root.with_file_name("elsewhere");
    let refused = repository.prepare(checkout).await.err().unwrap();
    assert!(refused.contains("core.worktree"), "{refused}");
}

#[tokio::test]
async fn files_outside_the_workspace_are_neither_deleted_nor_changed() {
    let repository = Repository::new();
    let session = || async {
        let mut checkout = repository.checkout();
        checkout.visible = Some(vec!["dir".into()]);
        repository.prepare(checkout).await.unwrap()
    };
    // The container has only `dir`, which another directory on the host stands for here.
    let partial = repository.dir.path().join("partial");
    fs::create_dir_all(partial.join("dir")).unwrap();
    let first = session().await;
    let private = first.private();
    let env = [("GIT_DIR", private.as_path()), ("GIT_WORK_TREE", &partial)];
    sh(
        &partial,
        "echo FOUR >dir/four; git add -A; git commit -q -m change; git status --short >status",
        &env,
    );
    assert_eq!(
        fs::read_to_string(partial.join("status")).unwrap(),
        "?? status\n"
    );
    fs::write(repository.root.join("dir/four"), "FOUR\n").unwrap();
    let commits = first.import().await.unwrap();
    assert_eq!(commits["held"], json!([]), "{commits}");
    assert_eq!(
        repository.host("git status --short; git ls-files | wc -l | tr -d ' '"),
        "4\n"
    );

    let second = session().await;
    second.agent("blob=$(echo x | git hash-object -w --stdin); git update-index --cacheinfo 100644,$blob,one; git commit -q -m outside");
    let commits = second.import().await.unwrap();
    assert!(
        held_ref(&commits).2.contains("outside the workspace"),
        "{commits}"
    );
    // A new branch would bring the change along with the next merge.
    let third = session().await;
    third.agent("git switch -q -c new; blob=$(echo y | git hash-object -w --stdin); git update-index --cacheinfo 100644,$blob,one; git commit -q -m outside");
    let commits = third.import().await.unwrap();
    let (name, _, reason) = held_ref(&commits);
    assert_eq!(name, "refs/heads/new");
    assert!(reason.contains("outside the workspace"), "{reason}");
}

#[tokio::test]
async fn files_that_a_sparse_checkout_leaves_out_do_not_look_deleted() {
    let repository = Repository::new();
    repository.host(
        "git switch -q -c other; echo 4 >dir/four; echo 5 >dir/five; echo 1 >one; git add .; git commit -q -m other;
        git switch -q -c changed main; echo 4 >dir/four; git commit -q -a -m changed;
        git switch -q main; git sparse-checkout set --no-cone '/*' '!/dir/'",
    );
    // Files inside the patterns, and changes to files that Git has marked already, are no problem.
    let commits = repository
        .run("echo new >new; git add new; git commit -q -m new; git merge -q -m merge changed")
        .await;
    assert_eq!(commits["held"], json!([]), "{commits}");
    assert_eq!(repository.host("git status --short"), "");
    let index = repository.host("git ls-files -v");
    let commits = repository.run("git merge -q -m merge other").await;
    let (_, kept_as, reason) = held_ref(&commits);
    assert!(
        reason.contains("dir/five") && reason.contains("sparse"),
        "{reason}"
    );
    assert_eq!(repository.host("git ls-files -v"), index);
    repository.host(&format!("git checkout -q .; git merge -q {kept_as}"));
    assert_eq!(
        repository.host("git status --short; ls dir 2>/dev/null || true"),
        ""
    );
}

#[tokio::test]
async fn content_that_a_filter_should_have_replaced_is_held_back() {
    let repository = Repository::new();
    repository.host(
        "echo '*.bin filter=large' >.gitattributes; git add .gitattributes; git commit -q -m attributes;
        git config filter.large.clean 'tr a-z A-Z'",
    );
    let agent = "rm .gitattributes; echo data >x.bin; git add x.bin; git commit -q -m large; git checkout -q .gitattributes";
    let commits = repository.run(agent).await;
    let (_, _, reason) = held_ref(&commits);
    assert!(
        reason.contains("x.bin") && reason.contains("\"large\""),
        "{reason}"
    );
    let commits = repository
        .run("echo x >one; git commit -q -m plain one")
        .await;
    assert_eq!(commits["held"], json!([]), "{commits}");
}

#[tokio::test]
async fn names_in_decomposed_unicode_do_not_enter_a_repository_that_composes_them() {
    let repository = Repository::new();
    // Git in the container never composes names, whatever its configuration says.
    let add = "git config core.precomposeUnicode false; git add -A; git commit -q -m add";
    let decomposed = "e\u{301}.txt";
    let session = async |composes: &str| {
        repository.host(&format!(
            "git config core.precomposeUnicode {composes}; echo {composes} >{decomposed}"
        ));
        let session = repository.session().await;
        session.agent(add);
        session.import().await.unwrap()
    };
    let commits = session("true").await;
    let (_, _, reason) = held_ref(&commits);
    assert!(reason.contains("decomposed"), "{reason}");
    let commits = session("false").await;
    assert_eq!(commits["held"], json!([]), "{commits}");
}

/// Only macOS finds a file under both forms of its name.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn tracked_files_with_decomposed_names_are_not_added_twice() {
    let repository = Repository::new();
    let (composed, decomposed) = ("\u{e9}/\u{e9} [1].txt", "e\u{301}/e\u{301} [1].txt");
    repository.host(&format!(
        "git config core.precomposeUnicode true; mkdir 'e\u{301}'; echo 1 >'{decomposed}'; git add -A; git commit -q -m names"
    ));
    let commits = repository
        .run(&format!(
            "git config core.precomposeUnicode false; echo 2 >'{composed}'; echo x >new; git add -A; git status --short >../status; git commit -q -m change"
        ))
        .await;
    assert_eq!(commits["held"], json!([]), "{commits}");
    assert_eq!(
        repository.host(&format!("git show 'main:{composed}'")),
        "2\n"
    );
    assert_eq!(
        repository.host("git status --short; git ls-files | wc -l | tr -d ' '"),
        "6\n"
    );
    let status = fs::read_to_string(repository.dir.path().join("status")).unwrap();
    assert_eq!(status.lines().count(), 2, "{status}");
}

#[tokio::test]
async fn importing_runs_no_hooks_and_waits_for_the_index() {
    let repository = Repository::new();
    let hook = "#!/bin/sh\ntouch \"$(dirname \"$0\")/ran\"\n";
    let session = repository.session().await;
    for name in ["reference-transaction", "post-index-change"] {
        let path = repository.root.join(".git/hooks").join(name);
        fs::write(&path, hook).unwrap();
        fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    }
    session.agent("echo x >one; git commit -q -m change one");
    let lock = repository.root.join(".git/index.lock");
    fs::write(&lock, "").unwrap();
    let release = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        fs::remove_file(&lock).unwrap();
    };
    let (commits, ()) = tokio::join!(session.import(), release);
    assert_eq!(commits.unwrap()["held"], json!([]));
    assert!(!repository.root.join(".git/hooks/ran").exists());
    repository.host("git update-ref refs/heads/x HEAD");
    assert!(
        repository.root.join(".git/hooks/ran").exists(),
        "the hook is inert"
    );
}

#[tokio::test]
async fn the_agent_gets_ignore_rules_and_identity_but_no_commands() {
    let repository = Repository::new();
    let ignore = repository.dir.path().join("ignore");
    fs::write(&ignore, "*.secret\n").unwrap();
    repository.host(&format!(
        "echo '*.log' >.git/info/exclude; git config core.excludesFile '{}'; git config core.hooksPath /hooks;
        git config remote.origin.url https://user:password@example.invalid; git config user.name 'A \"B\" \\C'",
        ignore.display()
    ));
    let session = repository.session().await;
    let private = session.private();
    // The container shows the private directory where the original is.
    let config = fs::read_to_string(private.join("config")).unwrap();
    assert!(config.contains(&format!(
        "excludesfile = \"{}/info/user-exclude\"",
        repository.root.join(".git").display()
    )));
    assert!(
        !config.contains("password") && !config.contains("hooks"),
        "{config}"
    );
    assert_eq!(
        fs::read_to_string(private.join("info/user-exclude")).unwrap(),
        "*.secret\n"
    );
    session.agent("git config core.excludesFile \"$GIT_DIR/info/user-exclude\"; touch a.log b.secret c; git add -A; git commit -q -m c");
    session.import().await.unwrap();
    assert_eq!(
        repository.host("git show --name-only --format=%an"),
        "A \"B\" \\C\n\nc\n"
    );
}

#[tokio::test]
async fn damaged_objects_are_rejected_and_the_repository_stays_unchanged() {
    let repository = Repository::new();
    let session = repository.session().await;
    // A tree with an entry that a checkout would write into the Git directory.
    session.agent(
        "blob=$(echo x | git hash-object -w --stdin); git config core.protectHFS false; git config core.protectNTFS false;
        tree=$(printf '100644 blob %s\\tconfig\\n' $blob | git mktree);
        tree=$(printf '40000 tree %s\\t.git\\n' $tree | git mktree);
        git update-ref refs/heads/main $(git commit-tree -p main -m bad $tree)",
    );
    let before = repository.state();
    let objects = repository.host("git count-objects -v");
    let problem = session.import().await.unwrap_err();
    assert!(problem.contains("did not pass verification"), "{problem}");
    assert_eq!(repository.state(), before);
    assert_eq!(repository.host("git count-objects -v"), objects);
}

#[test]
fn the_export_has_at_least_the_default_memory() {
    let memory = |memory: &str| {
        let run = json!({"kind":"docker","memory":memory});
        let export = export_sandbox(&export_options(&run).unwrap());
        // The same limits apply when the import is repeated.
        let flags = export_options(&export).unwrap().limits.flags();
        flags
            .iter()
            .find(|flag| flag.starts_with("--memory="))
            .cloned()
    };
    assert_eq!(memory("64m").as_deref(), Some("--memory=4g"));
    assert_eq!(memory("16g").as_deref(), Some("--memory=16g"));
}

#[tokio::test]
async fn commits_survive_the_removal_of_their_worktree() {
    let repository = Repository::new();
    let tree = repository.root.with_file_name("tree");
    repository.host("git worktree add -q -b task ../tree");
    let checkout = Checkout {
        root: tree.clone(),
        git_dir: repository.root.join(".git/worktrees/tree"),
        ..repository.checkout()
    };
    let session = repository.prepare(checkout).await.unwrap();
    session.agent(
        "echo x >one; git commit -q -m task one; git switch -q -c new; git commit -q --allow-empty -m new",
    );
    // The branch is even checked out again, but not where the agent worked.
    repository.host("git worktree remove --force ../tree; git switch -q task");
    let index = repository.host("git ls-files --stage; git status --short");
    let commits = session.import().await.unwrap();
    let (name, kept_as, reason) = held_ref(&commits);
    assert_eq!(name, "refs/heads/task");
    assert!(
        reason.contains("worktree no longer exists")
            && reason.contains(&*repository.root.to_string_lossy()),
        "{reason}"
    );
    assert_eq!(repository.host(&format!("git show {kept_as}:one")), "x\n");
    assert_eq!(commits["imported"][0]["ref"], "refs/heads/new");
    assert_eq!(
        repository.host("git ls-files --stage; git status --short"),
        index
    );

    let moved = repository.root.with_file_name("moved");
    fs::rename(&repository.root, moved).unwrap();
    let problem = session.try_importer().err().unwrap();
    let missing = repository.root.join(".git");
    assert!(
        problem.contains(&format!("{} does not exist", missing.display())),
        "{problem}"
    );
}

/// Ctrl-C in a terminal goes to every process in the group of the program that runs there.
#[tokio::test]
async fn imports_do_not_share_the_process_group_of_hbridge() {
    let repository = Repository::new();
    let session = repository.session().await;
    let group = "ps -o pgid= -p $$ | tr -d ' '";
    // SAFETY: getpgrp has no arguments and cannot fail.
    let own = unsafe { libc::getpgrp() }.to_string();
    let git = HostGit::new(&repository.root.join(".git"), LIMITS.time);
    let alias = format!("alias.group=!{group}");
    let of_git = git.text(&["-c", &alias, "group"]).await.unwrap();
    let file = repository.dir.path().join("group");
    let mut export = tokio::process::Command::new("sh");
    export
        .args(["-c", &format!("{group} >\"$0\"; echo")])
        .arg(&file);
    export::receive(export, &session, Part::Refs, 1)
        .await
        .unwrap();
    let of_export = fs::read_to_string(file).unwrap();
    for group in [of_git.trim(), of_export.trim()] {
        assert!(group.parse::<u32>().is_ok(), "{group}");
        assert_ne!(group, own);
    }
}

#[tokio::test]
async fn kept_work_can_be_loaded_and_imported_later() {
    let repository = Repository::new();
    let session = repository.session().await;
    session
        .agent("echo x >one; git commit -q -m change one; mv \"$GIT_DIR/HEAD\" \"$GIT_DIR/lost\"");
    let problem = session.import().await.unwrap_err();
    let active = CommitSession::load(session.directory.path()).err().unwrap();
    assert!(active.contains("still active"), "{active}");
    let issue = session.keep(&problem);
    assert_eq!(issue["resource"], "commits");
    let kept = PathBuf::from(issue["name"].as_str().unwrap());
    // A shell reads the directory from the command as it is shown to the user.
    let notice = notice(&json!({"cleanupIssues":[issue]}));
    let command = notice.split('`').nth(1).unwrap();
    let argument = command.strip_prefix("hbridge import-commits ").unwrap();
    let argument = repository.host(&format!("printf %s {argument}"));
    assert_eq!(Path::new(&argument), kept, "{notice}");
    assert_eq!(repository.host("git rev-list --count main"), "1\n");
    fs::rename(kept.join("git/lost"), kept.join("git/HEAD")).unwrap();
    // Loading and dropping it, as when an import is interrupted, deletes nothing.
    drop(CommitSession::load(&kept).unwrap());
    let session = CommitSession::load(&kept).unwrap();
    let commits = session.import().await.unwrap();
    assert_eq!(commits["imported"][0]["ref"], "refs/heads/main");
    assert_eq!(repository.host("git status --short"), "");
    // Repeating it once more finds everything in place.
    assert_eq!(session.import().await.unwrap(), Value::Null);
    let issues = work_directory::remove_all(vec![session.directory]).await;
    assert!(issues.is_empty(), "{issues:?}");
    assert!(!kept.exists());
    let problem = CommitSession::load(&repository.root).err().unwrap();
    assert!(
        problem.contains("not a directory with commits"),
        "{problem}"
    );
}
