//! The OS retry job (vcs.md section 10): installed once, never per queue, so the OS shows no
//! repeated background-item notices. It runs `javelin sync` only while the queue folder is
//! non-empty, and once at login (which recreates items lost in a crash).
//!
//! - macOS: a launchd agent with QueueDirectories on the queue folder and ThrottleInterval 60.
//! - Linux: a systemd user path unit (DirectoryNotEmpty, TriggerLimitIntervalSec=0) and a
//!   service with Restart=on-failure, RestartSec=60 and no start limit. Without lingering the
//!   queue waits for the next login; without systemd the sender stays alive while the queue
//!   has items.
//!
//! Files are generated as text and written into a folder the caller names. Only `load` and
//! `enable` touch the real launchd or systemd, and only when called.

use std::{
    fs, io,
    path::{Path, PathBuf},
    process::Command,
};

/// The command the OS runs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JobCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
}

impl JobCommand {
    fn words(&self) -> Vec<String> {
        std::iter::once(self.program.to_string_lossy().into_owned())
            .chain(self.args.iter().cloned())
            .collect()
    }
}

/// Whether the files in a folder are what this version would install.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JobStatus {
    Missing,
    Current,
    /// Installed, but not this text (an older version, or edited by hand).
    Outdated,
}

fn status_of(files: &[(PathBuf, String)]) -> io::Result<JobStatus> {
    let mut status = JobStatus::Current;
    for (path, text) in files {
        match fs::read_to_string(path) {
            Ok(found) if &found == text => {}
            Ok(_) => status = JobStatus::Outdated,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(JobStatus::Missing),
            Err(error) => return Err(error),
        }
    }
    Ok(status)
}

fn install_files(folder: &Path, files: &[(PathBuf, String)]) -> io::Result<()> {
    fs::create_dir_all(folder)?;
    for (path, text) in files {
        javelin_os::write_atomic(path, text.as_bytes(), true)?;
    }
    Ok(())
}

fn remove_files(files: &[(PathBuf, String)]) -> io::Result<()> {
    for (path, _) in files {
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn run(command: &mut Command) -> io::Result<()> {
    let output = command.output()?;
    if output.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "{:?} failed: {}",
            command,
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}

fn xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// The macOS job: one launchd agent.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LaunchdAgent {
    pub label: String,
    pub command: JobCommand,
    pub queue: PathBuf,
    /// Where the job's output goes; none discards it.
    pub log: Option<PathBuf>,
}

impl LaunchdAgent {
    pub fn file_name(&self) -> String {
        format!("{}.plist", self.label)
    }

    pub fn plist(&self) -> String {
        let mut out = String::from(concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" ",
            "\"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n",
            "<plist version=\"1.0\">\n<dict>\n",
        ));
        out += &format!(
            "  <key>Label</key>\n  <string>{}</string>\n",
            xml(&self.label)
        );
        out += "  <key>ProgramArguments</key>\n  <array>\n";
        for word in self.command.words() {
            out += &format!("    <string>{}</string>\n", xml(&word));
        }
        out += "  </array>\n";
        // The OS runs the job only while this folder is non-empty, and again while it stays so.
        out += &format!(
            "  <key>QueueDirectories</key>\n  <array>\n    <string>{}</string>\n  </array>\n",
            xml(&self.queue.to_string_lossy())
        );
        // At most one run a minute: the retry spacing the spec allows.
        out += "  <key>ThrottleInterval</key>\n  <integer>60</integer>\n";
        // Once at login: the run that recreates items lost in a crash.
        out += "  <key>RunAtLoad</key>\n  <true/>\n";
        out += "  <key>ProcessType</key>\n  <string>Background</string>\n";
        if let Some(log) = &self.log {
            let log = xml(&log.to_string_lossy());
            out += &format!("  <key>StandardOutPath</key>\n  <string>{log}</string>\n");
            out += &format!("  <key>StandardErrorPath</key>\n  <string>{log}</string>\n");
        }
        out += "</dict>\n</plist>\n";
        out
    }

    fn files(&self, folder: &Path) -> Vec<(PathBuf, String)> {
        vec![(folder.join(self.file_name()), self.plist())]
    }

    /// Writes the plist into `folder` (`~/Library/LaunchAgents` for real) and returns its path.
    pub fn install(&self, folder: &Path) -> io::Result<PathBuf> {
        install_files(folder, &self.files(folder))?;
        Ok(folder.join(self.file_name()))
    }

    pub fn uninstall(&self, folder: &Path) -> io::Result<()> {
        remove_files(&self.files(folder))
    }

    pub fn status(&self, folder: &Path) -> io::Result<JobStatus> {
        status_of(&self.files(folder))
    }

    /// Loads the installed agent into the user's launchd session. The only call that touches
    /// launchd; never made by a test.
    #[cfg(unix)]
    pub fn load(&self, folder: &Path) -> io::Result<()> {
        run(Command::new("launchctl")
            .arg("bootstrap")
            .arg(format!("gui/{}", user_id()))
            .arg(folder.join(self.file_name())))
    }

    #[cfg(unix)]
    pub fn unload(&self) -> io::Result<()> {
        run(Command::new("launchctl").arg("bootout").arg(format!(
            "gui/{}/{}",
            user_id(),
            self.label
        )))
    }
}

#[cfg(unix)]
fn user_id() -> u32 {
    // SAFETY: getuid takes no arguments, touches no memory and cannot fail.
    unsafe { libc::getuid() }
}

/// Quotes one ExecStart word for systemd: double quotes, with backslash, quote, `%` and `$`
/// escaped so the path is taken literally.
fn systemd_word(word: &str) -> String {
    let escaped = word
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%")
        .replace('$', "$$");
    format!("\"{escaped}\"")
}

/// Escapes a path for a unit setting that takes one path (DirectoryNotEmpty=).
fn systemd_path(path: &Path) -> String {
    path.to_string_lossy().replace('%', "%%")
}

/// The Linux job: a user path unit and the service it starts.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SystemdJob {
    /// The units are `<name>.path` and `<name>.service`.
    pub name: String,
    pub command: JobCommand,
    pub queue: PathBuf,
}

impl SystemdJob {
    pub fn path_unit(&self) -> String {
        format!(
            "[Unit]\n\
             Description=Javelin: send queued saves and Publishes while the queue is not empty\n\
             \n\
             [Path]\n\
             DirectoryNotEmpty={queue}\n\
             Unit={name}.service\n\
             TriggerLimitIntervalSec=0\n\
             \n\
             [Install]\n\
             WantedBy=default.target\n",
            queue = systemd_path(&self.queue),
            name = self.name,
        )
    }

    pub fn service_unit(&self) -> String {
        let exec: Vec<String> = self
            .command
            .words()
            .iter()
            .map(|w| systemd_word(w))
            .collect();
        format!(
            "[Unit]\n\
             Description=Javelin: drain queued saves and Publishes\n\
             StartLimitIntervalSec=0\n\
             \n\
             [Service]\n\
             Type=exec\n\
             ExecStart={exec}\n\
             Restart=on-failure\n\
             RestartSec=60\n\
             \n\
             [Install]\n\
             WantedBy=default.target\n",
            exec = exec.join(" "),
        )
    }

    fn files(&self, folder: &Path) -> Vec<(PathBuf, String)> {
        vec![
            (folder.join(format!("{}.path", self.name)), self.path_unit()),
            (
                folder.join(format!("{}.service", self.name)),
                self.service_unit(),
            ),
        ]
    }

    /// Writes both units into `folder` (`~/.config/systemd/user` for real).
    pub fn install(&self, folder: &Path) -> io::Result<Vec<PathBuf>> {
        let files = self.files(folder);
        install_files(folder, &files)?;
        Ok(files.into_iter().map(|(path, _)| path).collect())
    }

    pub fn uninstall(&self, folder: &Path) -> io::Result<()> {
        remove_files(&self.files(folder))
    }

    pub fn status(&self, folder: &Path) -> io::Result<JobStatus> {
        status_of(&self.files(folder))
    }

    /// Enables both units in the user's systemd manager and starts the path unit. The only
    /// call that touches systemd; never made by a test.
    pub fn enable(&self) -> io::Result<()> {
        run(Command::new("systemctl").args(["--user", "daemon-reload"]))?;
        run(Command::new("systemctl").args([
            "--user",
            "enable",
            "--now",
            &format!("{}.path", self.name),
        ]))?;
        run(Command::new("systemctl").args(["--user", "enable", &format!("{}.service", self.name)]))
    }

    pub fn disable(&self) -> io::Result<()> {
        run(Command::new("systemctl").args([
            "--user",
            "disable",
            "--now",
            &format!("{}.path", self.name),
            &format!("{}.service", self.name),
        ]))
    }
}

/// Whether systemd runs this machine: `/run/systemd/system` exists only when it is PID 1
/// (sd_booted). Most containers have no systemd; there the sender stays alive while the queue
/// has items.
pub fn systemd_booted(run_dir: &Path) -> bool {
    run_dir.join("systemd").join("system").is_dir()
}

/// Whether the user lingers: systemd keeps their manager, and so the job, running after
/// logout. `linger_dir` is `/var/lib/systemd/linger` for real.
pub fn lingering(linger_dir: &Path, user: &str) -> bool {
    !user.is_empty() && linger_dir.join(user).exists()
}

/// What `javelin doctor` reports about the job on Linux.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LinuxReport {
    pub systemd: bool,
    pub status: JobStatus,
    pub lingering: bool,
}

impl LinuxReport {
    pub fn check(
        job: &SystemdJob,
        unit_folder: &Path,
        run_dir: &Path,
        linger_dir: &Path,
        user: &str,
    ) -> io::Result<Self> {
        Ok(Self {
            systemd: systemd_booted(run_dir),
            status: job.status(unit_folder)?,
            lingering: lingering(linger_dir, user),
        })
    }

    /// The sentence status shows, if the job can't run the queue right now.
    pub fn note(&self) -> Option<&'static str> {
        if !self.systemd {
            Some(
                "no systemd: queued work is sent while the sender runs, which it does while the queue has items",
            )
        } else if self.status != JobStatus::Current {
            Some("the retry job is not installed: run `javelin hooks install`")
        } else if !self.lingering {
            Some("lingering is off: after logout the queue waits for the next login")
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command() -> JobCommand {
        JobCommand {
            program: PathBuf::from("/opt/javelin & co/bin/javelin"),
            args: vec!["sync".into(), "--os-job".into()],
        }
    }

    #[test]
    fn the_launchd_agent_holds_every_required_key() {
        let agent = LaunchdAgent {
            label: "codes.javelin.sync".into(),
            command: command(),
            queue: PathBuf::from("/Users/a/.javelin/queue"),
            log: None,
        };
        let plist = agent.plist();
        for needle in [
            "<key>Label</key>\n  <string>codes.javelin.sync</string>",
            "<string>/opt/javelin &amp; co/bin/javelin</string>\n    <string>sync</string>\n    <string>--os-job</string>",
            "<key>QueueDirectories</key>\n  <array>\n    <string>/Users/a/.javelin/queue</string>",
            "<key>ThrottleInterval</key>\n  <integer>60</integer>",
            "<key>RunAtLoad</key>\n  <true/>",
        ] {
            assert!(plist.contains(needle), "missing {needle:?} in\n{plist}");
        }
        // Kept alive by the queue alone, never by KeepAlive or a schedule.
        assert!(!plist.contains("KeepAlive") && !plist.contains("StartInterval"));
    }

    #[test]
    fn the_systemd_units_hold_every_required_key() {
        let job = SystemdJob {
            name: "javelin-sync".into(),
            command: command(),
            queue: PathBuf::from("/home/a/.javelin/queue"),
        };
        let path = job.path_unit();
        for needle in [
            "[Path]\n",
            "DirectoryNotEmpty=/home/a/.javelin/queue\n",
            "TriggerLimitIntervalSec=0\n",
            "Unit=javelin-sync.service\n",
        ] {
            assert!(path.contains(needle), "missing {needle:?} in\n{path}");
        }
        let service = job.service_unit();
        for needle in [
            "StartLimitIntervalSec=0\n",
            "ExecStart=\"/opt/javelin & co/bin/javelin\" \"sync\" \"--os-job\"\n",
            "Restart=on-failure\n",
            "RestartSec=60\n",
            "WantedBy=default.target\n",
        ] {
            assert!(service.contains(needle), "missing {needle:?} in\n{service}");
        }
        assert_eq!(systemd_word("50% $HOME \"q\""), "\"50%% $$HOME \\\"q\\\"\"");
    }

    #[test]
    fn install_status_and_uninstall_work_in_a_given_folder() {
        let dir = tempfile::tempdir().unwrap();
        let agent = LaunchdAgent {
            label: "codes.javelin.test".into(),
            command: command(),
            queue: dir.path().join("queue"),
            log: Some(dir.path().join("sync.log")),
        };
        let folder = dir.path().join("LaunchAgents");
        assert_eq!(agent.status(&folder).unwrap(), JobStatus::Missing);
        let path = agent.install(&folder).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), agent.plist());
        assert_eq!(agent.status(&folder).unwrap(), JobStatus::Current);
        fs::write(&path, "edited").unwrap();
        assert_eq!(agent.status(&folder).unwrap(), JobStatus::Outdated);
        agent.uninstall(&folder).unwrap();
        assert_eq!(agent.status(&folder).unwrap(), JobStatus::Missing);
        agent.uninstall(&folder).unwrap();

        let job = SystemdJob {
            name: "javelin-sync".into(),
            command: command(),
            queue: dir.path().join("queue"),
        };
        let units = dir.path().join("systemd");
        assert_eq!(job.install(&units).unwrap().len(), 2);
        assert_eq!(job.status(&units).unwrap(), JobStatus::Current);
        fs::remove_file(units.join("javelin-sync.service")).unwrap();
        assert_eq!(job.status(&units).unwrap(), JobStatus::Missing);
        job.uninstall(&units).unwrap();
    }

    #[test]
    fn lingering_and_systemd_are_read_from_the_folders_systemd_keeps() {
        let dir = tempfile::tempdir().unwrap();
        let linger = dir.path().join("linger");
        let run = dir.path().join("run");
        let job = SystemdJob {
            name: "javelin-sync".into(),
            command: command(),
            queue: dir.path().join("queue"),
        };
        let units = dir.path().join("units");
        let report = |user| LinuxReport::check(&job, &units, &run, &linger, user).unwrap();
        assert!(report("ada").note().unwrap().starts_with("no systemd"));
        fs::create_dir_all(run.join("systemd/system")).unwrap();
        assert!(report("ada").note().unwrap().contains("not installed"));
        job.install(&units).unwrap();
        assert!(
            report("ada")
                .note()
                .unwrap()
                .contains("waits for the next login")
        );
        fs::create_dir_all(&linger).unwrap();
        fs::write(linger.join("ada"), "").unwrap();
        assert_eq!(report("ada").note(), None);
        assert!(!lingering(&linger, "bob"));
        assert!(!lingering(&linger, ""));
    }
}
