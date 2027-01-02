use std::{
    env, fs, io,
    net::IpAddr,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use anyhow::{bail, Context as _};
use reqwest::Url;
use toml_edit::{table, value, Array, DocumentMut, InlineTable};

use super::cargo;

pub(super) struct CargoHome {
    path: PathBuf,
    legacy_config: Option<PathBuf>,
}

impl CargoHome {
    pub(super) fn new(path: PathBuf) -> anyhow::Result<Self> {
        // A new server at the same URL can serve different archives for the same versions.
        fs::create_dir(&path).context("Could not create a Cargo home for the rehearsal")?;
        let mut home = Self {
            path,
            legacy_config: None,
        };
        let Some(original) = cargo::home(&env::current_dir()?) else {
            return Ok(home);
        };

        let legacy = original.join("config");
        let config = original.join("config.toml");
        if legacy.try_exists()? {
            // Cargo's include key only accepts .toml files.
            home.legacy_config = Some(legacy);
        } else if config.try_exists()? {
            // Load settings at their original location so Cargo resolves relative paths correctly.
            let mut include = Array::new();
            include.push(config.to_str().context("Cargo configuration path must be UTF-8")?);
            let mut inherited = DocumentMut::new();
            inherited["include"] = value(include);
            fs::write(home.path.join("config.toml"), inherited.to_string())?;
        }

        for name in ["credentials", "credentials.toml"] {
            let source = original.join(name);
            let mut credentials = match fs::File::open(&source) {
                Ok(file) => file,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err).with_context(|| format!("Could not open {}", source.display())),
            };
            let mut private_copy = tempfile::NamedTempFile::new_in(&home.path)?;
            io::copy(&mut credentials, &mut private_copy).context("Could not copy Cargo credentials for rehearsal")?;
            private_copy.persist(home.path.join(name))?;
            break;
        }
        Ok(home)
    }

    pub(super) fn configure(&self, command: &mut Command) {
        command.env("CARGO_HOME", &self.path);
        if let Some(config) = &self.legacy_config {
            command.arg("--config").arg(config);
        }
    }
}

pub(super) fn registry_config(name: &str) -> anyhow::Result<DocumentMut> {
    if name == "crates-io"
        || name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        bail!("Specify a named local registry other than crates-io");
    }
    let index_env = format!("CARGO_REGISTRIES_{}_INDEX", name.to_ascii_uppercase().replace('-', "_"));
    let index = match env::var(&index_env) {
        Ok(value) => value,
        Err(env::VarError::NotPresent) => cargo::config_string(&["registries", name, "index"])?
            .with_context(|| format!("Set registries.{name}.index in Cargo config or set {index_env}"))?,
        Err(err) => return Err(err).with_context(|| format!("Could not read {index_env}")),
    };
    let url = index
        .strip_prefix("sparse+")
        .context("The local registry must use a sparse index")?;
    let url = loopback_url(url).context("Invalid local registry index URL")?;
    if !url.path().ends_with('/') || url.query().is_some() || url.fragment().is_some() {
        bail!("The local registry index URL must end in '/' and have no query or fragment");
    }
    let response = reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()?
        .get(url.join("config.json")?)
        .send()
        .with_context(|| {
            format!(
                "Could not read the index of local registry {name}. Start the registry before running the rehearsal"
            )
        })?;
    if !response.status().is_success() {
        bail!(
            "The local registry index must serve config.json directly, without authentication or redirects (HTTP {})",
            response.status()
        );
    }
    let config: serde_json::Value =
        serde_json::from_reader(response).context("Could not parse the local registry index configuration")?;
    loopback_url(
        config["api"]
            .as_str()
            .context("The local registry index has no publish API")?,
    )
    .context("Invalid local registry publish API URL")?;
    let mut cargo_config = DocumentMut::new();
    // Use the same index for validation and publishing even when the scratch checkout inherits different Cargo config.
    cargo_config["registries"] = table();
    cargo_config["registries"][name] = table();
    cargo_config["registries"][name]["index"] = value(index);
    cargo_config["patch"] = table();
    cargo_config["patch"]["crates-io"] = table();
    Ok(cargo_config)
}

pub(super) fn patch_dependency(config: &mut DocumentMut, registry: &str, name: &str, version: &semver::Version) {
    let mut patch = InlineTable::new();
    patch.insert("package", name.into());
    patch.insert("version", format!("={version}").into());
    patch.insert("registry", registry.into());
    config["patch"]["crates-io"][&format!("{name}-{version}")] = value(patch);
}

fn loopback_url(url: &str) -> anyhow::Result<Url> {
    let url = Url::parse(url)?;
    let host = url.host_str().unwrap_or_default();
    if matches!(url.scheme(), "http" | "https")
        && url.username().is_empty()
        && url.password().is_none()
        && (host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<IpAddr>()
                .is_ok_and(|ip| ip.is_loopback()))
    {
        Ok(url)
    } else {
        bail!("Expected an HTTP(S) loopback URL");
    }
}

pub(super) fn checkout(cwd: &Path) -> anyhow::Result<(tempfile::TempDir, PathBuf)> {
    let cwd = cwd.canonicalize()?;
    let repo = gix::discover(&cwd)?;
    let root = repo
        .workdir()
        .context("Rehearsing a release requires a Git worktree")?
        .canonicalize()?;
    let scratch = tempfile::tempdir()?;
    if scratch.path().canonicalize()?.starts_with(&root) {
        bail!("Set the temporary directory outside the Git worktree to rehearse the release");
    }
    let checkout = scratch
        .path()
        .join(root.file_name().context("Expected a repository directory name")?);
    git(Command::new("git")
        .args(["clone", "--shared", "--no-checkout", "--"])
        .arg(&root)
        .arg(&checkout))?;
    git(Command::new("git")
        .current_dir(&checkout)
        .env("GIT_INDEX_FILE", checkout.join(".git/index"))
        .args(["read-tree", "HEAD"]))?;
    copy_worktree(&root, &checkout, &root)?;

    Ok((scratch, checkout.join(cwd.strip_prefix(&root)?)))
}

fn git(command: &mut Command) -> anyhow::Result<()> {
    let output = command.output()?;
    if !output.status.success() {
        bail!(
            "Could not prepare a rehearsal checkout: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(())
}

fn copy_worktree(source: &Path, destination: &Path, root: &Path) -> anyhow::Result<()> {
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name();
        let kind = entry.file_type()?;
        if name == ".git" || (source == root && name == "target" && !kind.is_file()) {
            continue;
        }
        let path = entry.path();
        let destination = destination.join(name);
        if kind.is_dir() {
            fs::create_dir(&destination)?;
            copy_worktree(&path, &destination, root)?;
        } else if kind.is_symlink() {
            let target = fs::read_link(&path)?;
            let relative = source.strip_prefix(root)?.join(&target);
            if target.has_root()
                || gix::path::normalize(relative.into(), Path::new("")).is_none()
                || path.canonicalize().is_ok_and(|target| !target.starts_with(root))
            {
                let ignored = Command::new("git")
                    .current_dir(root)
                    .args(["check-ignore", "--quiet", "--"])
                    .arg(path.strip_prefix(root)?)
                    .status()?;
                if ignored.success() {
                    continue;
                }
                bail!(
                    "Rehearsal checkout cannot copy link '{}' outside the worktree",
                    path.display()
                );
            }
            #[cfg(unix)]
            std::os::unix::fs::symlink(&target, &destination)?;
            #[cfg(windows)]
            if path.is_dir() {
                std::os::windows::fs::symlink_dir(&target, &destination)?;
            } else {
                std::os::windows::fs::symlink_file(&target, &destination)?;
            }
            #[cfg(not(any(unix, windows)))]
            bail!("Rehearsal checkout cannot copy symlinks on this platform");
        } else if kind.is_file() {
            fs::copy(&path, destination)?;
        }
    }
    Ok(())
}
