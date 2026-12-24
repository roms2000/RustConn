//! Managed install of a Ruby gem (evil-winrm) into a private `GEM_HOME`.
//!
//! RustConn never installs Ruby. The install runs only when the host already
//! has Ruby, RubyGems and what the gem's native extensions need to build
//! ([`check_gem_env`]), and otherwise says what is missing.
//!
//! The gem file itself is downloaded over HTTPS and checked against the
//! component's pinned SHA256 before RubyGems sees it. RubyGems then resolves
//! the gem's dependencies from rubygems.org, and those are not pinned, so the
//! component is reported as not fully verified (see
//! `protocol::component_spec::is_unverified`).
//!
//! Layout under `<cli dir>/<install_subdir>`:
//! - `gems/`: the private `GEM_HOME` (gems, specifications, cache)
//! - `gembin/`: the launchers RubyGems writes
//! - `bin/<binary>`: a wrapper that sets `GEM_HOME` and `GEM_PATH`, then runs
//!   the launcher; this is the directory on the managed `PATH`

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use super::download::{SchemePolicy, download_with_progress_capped, enforce_checksum_policy};
use super::{
    CliDownloadError, CliDownloadResult, DownloadCancellation, DownloadProgress,
    DownloadableComponent, ProgressCallback,
};

/// The oldest Ruby the gem's dependencies are known to work with.
const MIN_RUBY: (u32, u32) = (2, 7);

/// The largest gem file accepted. The pinned gem is under 100 KB.
const MAX_GEM_BYTES: u64 = 5 * 1024 * 1024;

/// What the host offers for building a gem, as probed.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GemEnv {
    /// `RUBY_VERSION` of the `ruby` on `PATH`, when there is one.
    pub ruby_version: Option<String>,
    /// Whether a `gem` command is on `PATH`.
    pub has_gem: bool,
    /// What the native extensions need to build and the host lacks, by the
    /// name shown to the user: a C compiler (`cc`, `gcc` or `clang`), `make`,
    /// Ruby's development header `ruby.h`.
    pub missing_build_tools: Vec<&'static str>,
}

/// Where to get Ruby and the build tools, per distribution family.
const INSTALL_HINT: &str = "Install Ruby with its development files and build tools, \
    then try again. Debian and Ubuntu: sudo apt install ruby-full build-essential libreadline-dev. \
    Fedora: sudo dnf install ruby ruby-devel gcc make redhat-rpm-config readline-devel. \
    Arch: sudo pacman -S ruby base-devel. \
    openSUSE: sudo zypper install ruby-devel gcc make readline-devel.";

/// Judges a probed host: `Ok` when the gem can be installed, otherwise one
/// message that says what is missing and how to get it.
///
/// # Errors
///
/// Returns the message to show the user.
pub fn check_gem_env(env: &GemEnv) -> Result<(), String> {
    let Some(version) = env.ruby_version.as_deref() else {
        return Err(format!("Ruby was not found. {INSTALL_HINT}"));
    };
    match parse_ruby_version(version) {
        Some(found) if found >= MIN_RUBY => {}
        Some(_) => {
            return Err(format!(
                "Ruby {version} is too old; Ruby {}.{} or newer is needed. {INSTALL_HINT}",
                MIN_RUBY.0, MIN_RUBY.1
            ));
        }
        None => {
            return Err(format!(
                "The Ruby version `{version}` could not be read. {INSTALL_HINT}"
            ));
        }
    }
    if !env.has_gem {
        return Err(format!(
            "Ruby is installed, but the `gem` command is not. {INSTALL_HINT}"
        ));
    }
    if !env.missing_build_tools.is_empty() {
        return Err(format!(
            "Some of evil-winrm's dependencies are compiled during the install, and this \
             system lacks {}. {INSTALL_HINT}",
            env.missing_build_tools.join(", ")
        ));
    }
    Ok(())
}

/// `(major, minor)` of a Ruby version string such as `3.3.6` or `4.0.0.preview1`.
fn parse_ruby_version(version: &str) -> Option<(u32, u32)> {
    let mut parts = version.trim().split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    Some((major, minor))
}

/// How long a `ruby -e` probe or the post-install `-h` run may take.
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);

/// Probes the host for what [`check_gem_env`] judges.
pub async fn probe_gem_env() -> GemEnv {
    let path = super::get_extended_path();
    let on_path = |name: &str| find_on(&path, name).is_some();

    let Some(ruby) = find_on(&path, "ruby") else {
        return GemEnv::default();
    };
    let ruby_version = run_ruby(&ruby, &path, "print RUBY_VERSION").await;
    let headers = run_ruby(
        &ruby,
        &path,
        "require 'rbconfig'; print RbConfig::CONFIG['rubyhdrdir'].to_s",
    )
    .await
    .is_some_and(|dir| !dir.is_empty() && Path::new(&dir).join("ruby.h").is_file());

    let mut missing_build_tools = Vec::new();
    if !["cc", "gcc", "clang"].iter().any(|name| on_path(name)) {
        missing_build_tools.push("a C compiler");
    }
    if !on_path("make") {
        missing_build_tools.push("make");
    }
    if !headers {
        missing_build_tools.push("Ruby's development files (ruby.h)");
    }
    GemEnv {
        ruby_version,
        has_gem: on_path("gem"),
        missing_build_tools,
    }
}

/// The first `name` in a `:`-separated `path`.
fn find_on(path: &str, name: &str) -> Option<PathBuf> {
    std::env::split_paths(path)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

/// Runs `ruby -e <script>` and returns its trimmed output on success.
async fn run_ruby(ruby: &Path, path: &str, script: &str) -> Option<String> {
    let output = tokio::time::timeout(
        PROBE_TIMEOUT,
        tokio::process::Command::new(ruby)
            .args(["-e", script])
            .env("PATH", path)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Installs a `Gem` component: checks the host, downloads and verifies the
/// gem file, installs it with its dependencies into a private `GEM_HOME` and
/// writes the wrapper. Returns the wrapper's path.
///
/// A failed install removes what it wrote.
pub(super) async fn install_gem_component(
    component: &DownloadableComponent,
    cli_dir: &Path,
    scheme: SchemePolicy,
    progress_callback: ProgressCallback,
    cancel_token: DownloadCancellation,
) -> CliDownloadResult<PathBuf> {
    if crate::is_sandboxed() {
        return Err(CliDownloadError::NotAvailable(format!(
            "{} cannot be installed inside a sandbox",
            component.name
        )));
    }
    let url = component
        .download_url_for_arch()
        .ok_or_else(|| CliDownloadError::NotAvailable("No download URL".to_string()))?;

    report(&progress_callback, 0, "Checking Ruby...");
    check_gem_env(&probe_gem_env().await).map_err(CliDownloadError::MissingPrerequisite)?;
    check_cancel(&cancel_token)?;

    report(
        &progress_callback,
        0,
        &format!("Downloading {}...", component.name),
    );
    let bytes = download_with_progress_capped(
        url,
        scheme,
        MAX_GEM_BYTES,
        &progress_callback,
        &cancel_token,
    )
    .await?
    .into_bytes()?;
    check_cancel(&cancel_token)?;
    report(&progress_callback, 0, "Verifying checksum...");
    enforce_checksum_policy(component.checksum, component.name, &bytes)?;

    let root = cli_dir.join(component.install_subdir);
    let result = install_verified_gem(
        component,
        &root,
        &bytes,
        url,
        &progress_callback,
        &cancel_token,
    )
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_dir_all(&root).await;
    }
    result
}

/// The part of the install that writes to disk, so the caller can clean up.
async fn install_verified_gem(
    component: &DownloadableComponent,
    root: &Path,
    gem_bytes: &[u8],
    url: &str,
    progress_callback: &ProgressCallback,
    cancel_token: &DownloadCancellation,
) -> CliDownloadResult<PathBuf> {
    // A leftover of an earlier failed install must not leak into this one.
    if root.exists() {
        tokio::fs::remove_dir_all(root).await?;
    }
    let gems = root.join("gems");
    let gembin = root.join("gembin");
    let bin = root.join("bin");
    let pkg = root.join("pkg");
    for dir in [&gems, &gembin, &bin, &pkg] {
        tokio::fs::create_dir_all(dir).await?;
    }
    let file_name = url.rsplit('/').next().unwrap_or("component.gem");
    let gem_file = pkg.join(file_name);
    tokio::fs::write(&gem_file, gem_bytes).await?;

    report(
        progress_callback,
        0,
        &format!("Installing {} and its dependencies...", component.name),
    );
    run_gem_install(&gem_file, &gems, &gembin, cancel_token).await?;
    let _ = tokio::fs::remove_dir_all(&pkg).await;

    let launcher = gembin.join(component.binary_name);
    if !launcher.is_file() {
        return Err(CliDownloadError::GemInstallFailed(format!(
            "RubyGems did not create the {} launcher",
            component.binary_name
        )));
    }

    let wrapper = bin.join(component.binary_name);
    tokio::fs::write(&wrapper, wrapper_script(component.name, &gems, &launcher)).await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = tokio::fs::metadata(&wrapper).await?.permissions();
        perms.set_mode(0o755);
        tokio::fs::set_permissions(&wrapper, perms).await?;
    }

    verify_wrapper(&wrapper, cancel_token).await?;
    report(progress_callback, 100, "Done");
    Ok(wrapper)
}

/// `gem install <file>` into the private home, with the user's gem
/// configuration and user install turned off.
async fn run_gem_install(
    gem_file: &Path,
    gems: &Path,
    gembin: &Path,
    cancel_token: &DownloadCancellation,
) -> CliDownloadResult<()> {
    let mut child = tokio::process::Command::new("gem")
        .arg("install")
        .arg(gem_file)
        .args([
            "--no-document",
            "--no-user-install",
            "--norc",
            "--install-dir",
        ])
        .arg(gems)
        .arg("--bindir")
        .arg(gembin)
        .args(["--clear-sources", "--source", "https://rubygems.org"])
        .env("PATH", super::get_extended_path())
        .env("GEM_HOME", gems)
        .env("GEM_PATH", gems)
        .env_remove("RUBYOPT")
        .env_remove("RUBYLIB")
        .env_remove("GEM_SOURCE")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;

    let out_task = tokio::spawn(read_all(child.stdout.take()));
    let err_task = tokio::spawn(read_all(child.stderr.take()));

    // The native extensions compile, which takes a minute on a slow machine.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(600);
    let status = loop {
        if cancel_token.is_cancelled() {
            let _ = child.kill().await;
            return Err(CliDownloadError::Cancelled);
        }
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if tokio::time::Instant::now() >= deadline {
            let _ = child.kill().await;
            return Err(CliDownloadError::GemInstallFailed(
                "the install took longer than ten minutes".to_string(),
            ));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };

    let _ = out_task.await;
    let stderr = err_task.await.unwrap_or_default();
    if status.success() {
        tracing::debug!("gem install finished");
        Ok(())
    } else {
        tracing::error!("gem install failed: {stderr}");
        Err(CliDownloadError::GemInstallFailed(last_lines(&stderr, 6)))
    }
}

/// Everything a child process wrote to a pipe, lossily decoded.
async fn read_all<R: tokio::io::AsyncRead + Unpin>(pipe: Option<R>) -> String {
    use tokio::io::AsyncReadExt;
    let Some(mut pipe) = pipe else {
        return String::new();
    };
    let mut buf = Vec::new();
    let _ = pipe.read_to_end(&mut buf).await;
    String::from_utf8_lossy(&buf).into_owned()
}

/// The last `count` non-empty lines of `text`.
fn last_lines(text: &str, count: usize) -> String {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let start = lines.len().saturating_sub(count);
    lines[start..].join("\n")
}

/// The wrapper: the private gem home in the environment, then the launcher.
fn wrapper_script(name: &str, gems: &Path, launcher: &Path) -> String {
    format!(
        "#!/bin/sh\n\
         # Wrapper for {name}, written by RustConn.\n\
         GEM_HOME={gems}\n\
         GEM_PATH={gems}\n\
         export GEM_HOME GEM_PATH\n\
         exec {launcher} \"$@\"\n",
        gems = sh_quote(gems),
        launcher = sh_quote(launcher),
    )
}

/// POSIX single-quote form of a path.
fn sh_quote(path: &Path) -> String {
    crate::shell_escape::escape_path(&path.to_string_lossy())
}

/// Runs the wrapper once so a broken install fails now, not at the first
/// connection. The client accepts `-h`.
async fn verify_wrapper(
    wrapper: &Path,
    cancel_token: &DownloadCancellation,
) -> CliDownloadResult<()> {
    let run = tokio::process::Command::new(wrapper)
        .arg("-h")
        .env("PATH", super::get_extended_path())
        .env_remove("RUBYOPT")
        .env_remove("RUBYLIB")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::select! {
        result = tokio::time::timeout(PROBE_TIMEOUT, run) => match result {
            Ok(output) => output?,
            Err(_) => {
                return Err(CliDownloadError::GemInstallFailed(
                    "the installed client did not answer within 30 seconds".to_string(),
                ));
            }
        },
        () = wait_cancelled(cancel_token) => return Err(CliDownloadError::Cancelled),
    };
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    Err(CliDownloadError::GemInstallFailed(format!(
        "the installed client does not start: {}",
        last_lines(&stderr, 4)
    )))
}

/// Resolves once `token` is cancelled.
async fn wait_cancelled(token: &DownloadCancellation) {
    while !token.is_cancelled() {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}
fn check_cancel(token: &DownloadCancellation) -> CliDownloadResult<()> {
    if token.is_cancelled() {
        Err(CliDownloadError::Cancelled)
    } else {
        Ok(())
    }
}

fn report(callback: &ProgressCallback, done: u64, status: &str) {
    if let Some(cb) = callback {
        cb(DownloadProgress {
            downloaded: done,
            total: None,
            status: status.to_string(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready() -> GemEnv {
        GemEnv {
            ruby_version: Some("3.3.6".to_string()),
            has_gem: true,
            missing_build_tools: Vec::new(),
        }
    }

    #[test]
    fn a_complete_host_passes() {
        assert_eq!(check_gem_env(&ready()), Ok(()));
    }

    #[test]
    fn no_ruby_says_how_to_get_it() {
        let message = check_gem_env(&GemEnv::default()).unwrap_err();
        assert!(message.starts_with("Ruby was not found."), "{message}");
        assert!(message.contains("apt install ruby-full"), "{message}");
    }

    #[test]
    fn an_old_ruby_is_refused() {
        let env = GemEnv {
            ruby_version: Some("2.6.10".to_string()),
            ..ready()
        };
        let message = check_gem_env(&env).unwrap_err();
        assert!(message.contains("too old"), "{message}");
    }

    #[test]
    fn a_ruby_version_that_cannot_be_read_is_reported() {
        let env = GemEnv {
            ruby_version: Some("ruby".to_string()),
            ..ready()
        };
        assert!(
            check_gem_env(&env)
                .unwrap_err()
                .contains("could not be read")
        );
    }

    #[test]
    fn ruby_without_gem_is_reported() {
        let env = GemEnv {
            has_gem: false,
            ..ready()
        };
        assert!(check_gem_env(&env).unwrap_err().contains("`gem` command"));
    }

    #[test]
    fn missing_build_tools_are_all_named() {
        let env = GemEnv {
            missing_build_tools: vec!["a C compiler", "make", "Ruby's development files (ruby.h)"],
            ..ready()
        };
        let message = check_gem_env(&env).unwrap_err();
        assert!(message.contains("a C compiler, make, Ruby's development files"));
    }

    #[test]
    fn ruby_versions_parse_to_major_and_minor() {
        assert_eq!(parse_ruby_version("3.3.6"), Some((3, 3)));
        assert_eq!(parse_ruby_version("4.0.0.preview1"), Some((4, 0)));
        assert_eq!(parse_ruby_version("3"), None);
        assert_eq!(parse_ruby_version(""), None);
    }

    #[test]
    fn the_wrapper_quotes_its_paths_and_sets_the_gem_home() {
        let script = wrapper_script(
            "evil-winrm",
            Path::new("/home/it's me/gems"),
            Path::new("/home/it's me/gembin/evil-winrm"),
        );
        assert!(script.starts_with("#!/bin/sh\n"));
        assert!(script.contains("GEM_HOME='/home/it'\\''s me/gems'\n"));
        assert!(script.contains("GEM_PATH='/home/it'\\''s me/gems'\n"));
        assert!(script.ends_with("exec '/home/it'\\''s me/gembin/evil-winrm' \"$@\"\n"));
    }

    #[test]
    fn only_the_tail_of_a_long_error_is_kept() {
        let text = "a\n\nb\nc\nd\n";
        assert_eq!(last_lines(text, 2), "c\nd");
        assert_eq!(last_lines("only", 5), "only");
    }
}
