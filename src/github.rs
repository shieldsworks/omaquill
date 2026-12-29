//! Opt-in, one-way project backups. Only the systemd user service uploads.
use omaquill::{
    fsdir,
    project::{Kind, Project, timestamp},
    sha1, state,
};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

type Result<T> = std::result::Result<T, String>;

fn error(e: impl std::fmt::Display) -> String {
    e.to_string()
}

#[derive(Clone, Debug, PartialEq)]
pub struct Book {
    pub path: PathBuf,
    pub id: String,
}

impl Book {
    pub fn new(project: &Project) -> Option<Self> {
        let path = project.path.canonicalize().ok()?;
        let uuid = project.root_folder(Kind::Draft)?.uuid;
        let name = path.to_str()?;
        if uuid.is_empty() || name.contains(['\n', '\r']) {
            return None;
        }
        let id = sha1::hex(format!("{name}\0{uuid}").as_bytes());
        Some(Self { path, id })
    }

    pub fn dir(&self) -> PathBuf {
        directory(&self.id)
    }
    pub fn enabled(&self) -> bool {
        self.dir().join("destination").is_file()
    }
    fn unit(&self) -> String {
        format!("omaquill-github-{}", self.id)
    }

    pub fn start(&self) -> Result<()> {
        control(&["start", "--no-block", &format!("{}.service", self.unit())])
    }

    // Start systemctl before the last GTK window exits. The user manager
    // owns the upload even after the editor process terminates.
    pub fn on_close(&self) {
        let child = Command::new("systemctl")
            .args([
                "--user",
                "start",
                "--no-block",
                &format!("{}.service", self.unit()),
            ])
            .spawn();
        if let Ok(mut child) = child {
            std::thread::spawn(move || child.wait());
        } else {
            let _ = write(
                &self.dir().join("status"),
                "Could not start the backup service.",
            );
        }
    }

    pub fn disable(&self) -> Result<()> {
        let unit = self.unit();
        fs::remove_file(self.dir().join("destination")).map_err(error)?;
        let disabled = control(&["disable", "--now", &format!("{unit}.timer")]);
        let stopped = control(&["stop", &format!("{unit}.service")]);
        disabled.and(stopped)?;
        let units = state::config_dir().with_file_name("systemd").join("user");
        for suffix in ["timer", "service"] {
            fs::remove_file(units.join(format!("{unit}.{suffix}"))).map_err(error)?;
        }
        control(&["daemon-reload"])
    }

    pub fn setup(&self, login: &str, name: &str) -> Result<()> {
        if !valid_name(name) {
            return Err(
                "Use 1–100 letters, numbers, dots, underscores or hyphens for the repository name."
                    .into(),
            );
        }
        if self.enabled() {
            return Err("Backups are already configured.".into());
        }
        self.prepare()?;
        if account()? != login {
            return Err("The signed-in GitHub account changed. Open setup again.".into());
        }
        let repo = format!("{login}/{name}");
        let create_error = "Could not create a private repository. Check your connection and choose an unused name.";
        let created = api(
            "user/repos",
            &[
                "-X",
                "POST",
                "-f",
                &format!("name={name}"),
                "-F",
                "private=true",
                "-F",
                "auto_init=true",
                "--jq",
                ".id",
            ],
            None,
        )
        .map_err(|_| create_error.to_string())?;
        let record = api(&format!("repos/{repo}"), &["--jq", METADATA], None)?;
        let id = verify(&record, &repo, Some(&created))?;
        let branch = record
            .split_whitespace()
            .nth(3)
            .ok_or("Missing default branch")?;
        self.install(&repo, id, branch)
    }

    fn prepare(&self) -> Result<()> {
        control(&["show-environment"])?;
        let base = state::state_dir();
        fs::create_dir_all(&base).map_err(error)?;
        fsdir::Dir::open(&base)
            .and_then(|d| d.private_dir("github".as_ref()))
            .and_then(|d| d.private_dir(self.id.as_ref()))
            .map_err(error)?;
        self.write_units()
    }

    fn write_units(&self) -> Result<()> {
        let units = state::config_dir().with_file_name("systemd").join("user");
        fs::create_dir_all(&units).map_err(error)?;
        let unit = self.unit();
        let exe = std::env::current_exe().map_err(error)?;
        if !exe.is_file() {
            return Err("Restart Omaquill before setting up backups.".into());
        }
        let exe = exe
            .to_str()
            .filter(|s| !s.contains(['\r', '\n']))
            .ok_or("Invalid application path")?;
        let exe = exe
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('%', "%%")
            .replace('$', "$$");
        let service = format!(
            "[Unit]\nDescription=Back up an Omaquill project to GitHub\n[Service]\nType=oneshot\nUMask=0077\nTimeoutStartSec=5min\nExecStart=\"{exe}\" github-backup {}\n",
            self.id
        );
        let timer = "[Unit]\nDescription=Check for changes to an Omaquill project\n[Timer]\nOnStartupSec=2min\nOnUnitActiveSec=15min\nAccuracySec=10s\n[Install]\nWantedBy=timers.target\n";
        write(&units.join(format!("{unit}.service")), &service)?;
        write(&units.join(format!("{unit}.timer")), timer)?;
        control(&["daemon-reload"])
    }

    fn install(&self, repo: &str, id: &str, branch: &str) -> Result<()> {
        let dir = self.dir();
        let unit = self.unit();
        let destination = dir.join("destination");
        let _ = fs::remove_file(dir.join("success"));
        write(&dir.join("status"), "Waiting for first backup")?;
        write(
            &destination,
            &format!("{}\n{repo}\n{id}\n{branch}\n", self.path.display()),
        )?;
        if let Err(e) = control(&["enable", "--now", &format!("{unit}.timer")]) {
            let _ = fs::remove_file(destination);
            return Err(e);
        }
        self.start()
    }
}

fn directory(id: &str) -> PathBuf {
    state::state_dir().join("github").join(id)
}
fn write(path: &Path, text: &str) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fsdir::write_atomic(path, text.as_bytes()).map_err(error)?;
    let parent = path.parent().ok_or("Missing state directory")?;
    let name = path.file_name().ok_or("Missing state filename")?;
    fsdir::Dir::open(parent)
        .and_then(|d| d.open_file(Path::new(name)))
        .and_then(|f| f.set_permissions(fs::Permissions::from_mode(0o600)))
        .map_err(error)
}
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && !name.to_ascii_lowercase().ends_with(".git")
        && name.len() <= 100
        && !matches!(name, "." | "..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}
fn control(args: &[&str]) -> Result<()> {
    let status = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .stdout(Stdio::null())
        .status()
        .map_err(error)?;
    if status.success() {
        Ok(())
    } else {
        Err("Could not manage the systemd user backup schedule.".into())
    }
}

fn api(endpoint: &str, args: &[&str], input: Option<&str>) -> Result<String> {
    let mut cmd = Command::new("gh");
    cmd.args(["api", "--hostname", "github.com", endpoint])
        .args(args)
        .env("GH_PROMPT_DISABLED", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if input.is_some() {
        cmd.args(["--input", "-"]);
    }
    let mut child = cmd
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .spawn()
        .map_err(|_| "Install GitHub CLI (gh) to use GitHub backups.".to_string())?;
    let sent = if let Some(data) = input {
        child
            .stdin
            .take()
            .ok_or("No GitHub input stream")?
            .write_all(data.as_bytes())
    } else {
        Ok(())
    };
    let output = child.wait_with_output().map_err(error)?;
    sent.map_err(error)?;
    if !output.status.success() {
        return Err(
            "GitHub unavailable. Check your connection, sign-in and repository access.".into(),
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

pub fn account() -> Result<String> {
    api("user", &["--jq", ".login"], None)
}

const METADATA: &str = r#"[.full_name, (.id|tostring), .visibility, .default_branch, (.permissions.push|tostring), (.archived|tostring)] | join(" ")"#;

fn verify<'a>(record: &'a str, repo: &str, expected: Option<&str>) -> Result<&'a str> {
    let fields = record.split_whitespace().collect::<Vec<_>>();
    let [owner, id, "private", branch, "true", "false"] = fields.as_slice() else {
        return Err("Backup paused. GitHub must confirm a private, writable repository.".into());
    };
    if !owner.eq_ignore_ascii_case(repo)
        || id.parse::<u64>().is_err()
        || expected.is_some_and(|v| v != *id)
        || !valid_name(branch)
    {
        return Err("Backup paused. The GitHub destination changed.".into());
    }
    Ok(id)
}

pub fn run(id: &str) -> Result<()> {
    if id.len() != 40 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Invalid project ID".into());
    }
    let dir = directory(id);
    let status = dir.join("status");
    write(&status, "Checking GitHub…")?;
    match sync(id, &dir) {
        Ok(()) => {
            write(&dir.join("success"), &timestamp())?;
            write(&status, "Up to date")
        }
        Err(e) => {
            write(&status, &format!("{e} Retrying in 15 minutes."))?;
            Err(e)
        }
    }
}

fn sync(id: &str, dir: &Path) -> Result<()> {
    let config = fs::read_to_string(dir.join("destination")).map_err(error)?;
    let lines = config.lines().collect::<Vec<_>>();
    let [path, repo, number, branch] = lines.as_slice() else {
        return Err("Invalid backup configuration".into());
    };
    if !repo
        .split_once('/')
        .is_some_and(|(a, b)| valid_name(a) && valid_name(b))
        || !valid_name(branch)
    {
        return Err("Invalid GitHub destination".into());
    }
    let project = Project::open(Path::new(path)).map_err(error)?;
    if Book::new(&project).is_none_or(|book| book.id != id) {
        return Err("The project at this location changed.".into());
    }
    let record = api(&format!("repos/{repo}"), &["--jq", METADATA], None)?;
    verify(&record, repo, Some(number))?;
    let data = omaquill::project::github_archive(&project).map_err(error)?;
    let digest = blob(&data);
    let previous = api(
        &format!("repos/{repo}/git/trees/{branch}"),
        &[
            "--jq",
            r#"if .truncated then error("Incomplete tree") else (.tree[] | select(.path=="omaquill.zip") | .sha) end"#,
        ],
        None,
    )?;
    if digest == previous {
        return Ok(());
    }
    let mut body = format!(
        r#"{{"message":"Back up Omaquill project","branch":"{branch}","content":"{}""#,
        gtk::glib::base64_encode(&data)
    );
    if !previous.is_empty() {
        if previous.len() != 40 || !previous.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("Unexpected GitHub file ID".into());
        }
        body.push_str(&format!(r#","sha":"{previous}""#));
    }
    body.push('}');
    if fs::read_to_string(dir.join("destination")).map_err(error)? != config {
        return Err("Backup destination changed.".into());
    }
    let uploaded = api(
        &format!("repos/{repo}/contents/omaquill.zip"),
        &["-X", "PUT", "--jq", ".content.sha"],
        Some(&body),
    )?;
    if uploaded != digest {
        return Err("GitHub did not confirm the uploaded ZIP.".into());
    }
    Ok(())
}

fn blob(bytes: &[u8]) -> String {
    let mut data = format!("blob {}\0", bytes.len()).into_bytes();
    data.extend_from_slice(bytes);
    sha1::hex(&data)
}

/// Connect an existing private repository without writing to its default branch.
pub fn connect(args: &[String]) -> Result<()> {
    let [path, repo] = args else {
        return Err("Expected PROJECT.scriv OWNER/REPO".into());
    };
    if !repo
        .split_once('/')
        .is_some_and(|(a, b)| valid_name(a) && valid_name(b))
    {
        return Err("Invalid repository".into());
    }
    let project = Project::open(Path::new(path)).map_err(error)?;
    let book = Book::new(&project).ok_or("Invalid project")?;
    if book.enabled() {
        return Err("Already configured".into());
    }
    let record = api(&format!("repos/{repo}"), &["--jq", METADATA], None)?;
    let id = verify(&record, repo, None)?;
    book.prepare()?;
    let branch = record.split_whitespace().nth(3).ok_or("Missing branch")?;
    let sha = api(
        &format!("repos/{repo}/git/ref/heads/{branch}"),
        &["--jq", ".object.sha"],
        None,
    )?;
    api(
        &format!("repos/{repo}/git/refs"),
        &[
            "-X",
            "POST",
            "-f",
            "ref=refs/heads/omaquill-backups",
            "-f",
            &format!("sha={sha}"),
        ],
        None,
    )?;
    book.install(repo, id, "omaquill-backups")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn only_the_pinned_private_destination_is_allowed() {
        let repo = "writer/book";
        assert!(verify("writer/book 12 private main true false", repo, Some("12")).is_ok());
        for record in [
            "writer/book 12 public main true false",
            "writer/book 13 private main true false",
            "other/book 12 private main true false",
            "writer/book 12 private main false false",
            "writer/book 12 private main true true",
        ] {
            assert!(verify(record, repo, Some("12")).is_err());
        }
        for name in [
            "",
            ".",
            "..",
            "../other",
            "x\ny",
            "a/b",
            "a?token=x",
            "book.git",
            "book.GIT",
        ] {
            assert!(!valid_name(name));
        }
        assert_eq!(blob(b"hello\n"), "ce013625030ba8dba906f756967f9e9ca394464a");
    }

    #[test]
    fn private_setup_and_scheduled_backup() {
        const CHILD: &str = "OMAQUILL_GITHUB_TEST_ROOT";
        if let Some(root) = std::env::var_os(CHILD) {
            let root = PathBuf::from(root);
            let project = Project::create(&root.join("A Book.scriv")).unwrap();
            let book = Book::new(&project).unwrap();
            assert!(!book.enabled());
            assert!(book.setup("different-account", "book").is_err());
            let args = [book.path.display().to_string(), "writer/book".into()];
            fs::write(root.join("no-manager"), "").unwrap();
            assert!(connect(&args).is_err());
            assert!(!root.join("branch").exists());
            fs::remove_file(root.join("no-manager")).unwrap();
            connect(&args).unwrap();
            assert!(root.join("branch").exists());
            assert!(
                fs::read_to_string(book.dir().join("destination"))
                    .unwrap()
                    .ends_with("omaquill-backups\n")
            );
            book.disable().unwrap();
            book.setup("writer", "book").unwrap();
            for file in [
                book.dir(),
                book.dir().join("destination"),
                book.dir().join("status"),
            ] {
                assert_eq!(fs::metadata(file).unwrap().permissions().mode() & 0o077, 0);
            }
            assert!(run("../invalid").is_err());
            for record in [
                "writer/book 42 public main true false",
                "writer/book 52 private main true false",
            ] {
                fs::write(root.join("metadata"), record).unwrap();
                assert!(run(&book.id).is_err());
                assert!(!root.join("body").exists());
            }
            fs::remove_file(root.join("metadata")).unwrap();
            let parked = root.join("original");
            fs::rename(&book.path, &parked).unwrap();
            Project::create(&book.path).unwrap();
            assert!(run(&book.id).unwrap_err().contains("location changed"));
            fs::rename(&book.path, root.join("replacement")).unwrap();
            fs::rename(parked, &book.path).unwrap();
            assert!(book.enabled());
            let timer = state::config_dir()
                .with_file_name("systemd")
                .join("user")
                .join(format!("{}.timer", book.unit()));
            assert!(
                fs::read_to_string(timer)
                    .unwrap()
                    .contains("OnUnitActiveSec=15min")
            );
            let archive = omaquill::project::github_archive(&project).unwrap();
            let folder = project.folder().unwrap();
            folder
                .write_atomic(Path::new(".git"), b"private git information", false)
                .unwrap();
            symlink(root.join("gh"), book.path.join("outside")).unwrap();
            assert_eq!(
                archive,
                omaquill::project::github_archive(&project).unwrap()
            );
            fs::write(root.join("digest"), blob(&archive)).unwrap();
            run(&book.id).unwrap();
            let body = fs::read_to_string(root.join("body")).unwrap();
            assert!(body.contains(&*gtk::glib::base64_encode(&archive)));
            assert!(body.contains(r#""branch":"main""#));
            fs::rename(root.join("digest"), root.join("remote")).unwrap();
            fs::remove_file(root.join("body")).unwrap();
            run(&book.id).unwrap();
            assert!(!root.join("body").exists());
            let success = fs::read(book.dir().join("success")).unwrap();
            fs::write(root.join("offline"), "").unwrap();
            assert!(run(&book.id).is_err());
            assert_eq!(fs::read(book.dir().join("success")).unwrap(), success);
            fs::remove_file(root.join("offline")).unwrap();
            folder
                .write_atomic(Path::new("notes.txt"), b"New draft", false)
                .unwrap();
            fs::write(
                root.join("digest"),
                blob(&omaquill::project::github_archive(&project).unwrap()),
            )
            .unwrap();
            run(&book.id).unwrap();
            assert!(
                fs::read_to_string(root.join("body"))
                    .unwrap()
                    .contains(&blob(&archive))
            );
            book.disable().unwrap();
            assert!(!book.enabled());
            assert!(run(&book.id).is_err());
            return;
        }
        let root = std::env::temp_dir().join(format!("omaquill-github-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        for (name, script) in [
            (
                "systemctl",
                "#!/bin/sh\ntest ! -f \"$OMAQUILL_GITHUB_TEST_ROOT/no-manager\"",
            ),
            (
                "gh",
                r#"#!/bin/sh
set -eu
cd "$OMAQUILL_GITHUB_TEST_ROOT"
test ! -f offline || exit 1
case "$4" in
    user) echo writer ;;
    user/repos) case "$*" in *private=true*auto_init=true*) echo 42 ;; *) exit 1 ;; esac ;;
    repos/writer/book) if test -f metadata; then cat metadata; else echo 'writer/book 42 private main true false'; fi ;;
    repos/writer/book/git/ref/heads/main) echo abc ;;
    repos/writer/book/git/refs) case "$*" in *ref=refs/heads/omaquill-backups*sha=abc*) touch branch ;; *) exit 1 ;; esac ;;
    repos/writer/book/git/trees/main) if test -f remote; then cat remote; fi ;;
    repos/writer/book/contents/omaquill.zip) cat >body; cat digest ;;
    *) exit 1 ;;
esac"#,
            ),
        ] {
            let file = root.join(name);
            fs::write(&file, script).unwrap();
            fs::set_permissions(file, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "github::tests::private_setup_and_scheduled_backup",
                "--nocapture",
            ])
            .env(CHILD, &root)
            .env("XDG_STATE_HOME", root.join("state"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("PATH", format!("{}:/usr/bin", root.display()))
            .status()
            .unwrap();
        fs::remove_dir_all(root).unwrap();
        assert!(status.success());
    }
}
