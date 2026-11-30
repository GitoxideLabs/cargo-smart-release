use cargo_metadata::Package;
use semver::{Prerelease, Version};

use crate::Context;

#[derive(Copy, Clone)]
pub enum BumpSpec {
    Auto,
    Keep,
    Patch,
    Minor,
    Major,
}

impl std::fmt::Display for BumpSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            BumpSpec::Auto => "auto",
            BumpSpec::Keep => "no",
            BumpSpec::Patch => "patch",
            BumpSpec::Minor => "minor",
            BumpSpec::Major => "major",
        })
    }
}

#[allow(clippy::ptr_arg)]
pub(crate) fn select_publishee_bump_spec(name: &String, ctx: &Context) -> BumpSpec {
    if ctx.crate_names.contains(name) {
        ctx.bump
    } else {
        ctx.bump_dependencies
    }
}

/// Returns true if this would be a breaking change for `v`.
fn bump_major_minor_patch(v: &mut semver::Version, bump_spec: BumpSpec) -> bool {
    use BumpSpec::*;
    match bump_spec {
        Major => {
            v.major += 1;
            v.minor = 0;
            v.patch = 0;
            v.pre = Prerelease::EMPTY;
            true
        }
        Minor => {
            v.minor += 1;
            v.patch = 0;
            v.pre = Prerelease::EMPTY;
            is_pre_release(v)
        }
        Patch => {
            v.patch += 1;
            v.pre = Prerelease::EMPTY;
            false
        }
        Keep | Auto => unreachable!("BUG: auto mode or keep are unsupported"),
    }
}

#[derive(Clone, Debug)]
pub struct Bump {
    pub next_release: semver::Version,
    /// The current version of the crate as read from Cargo.toml.
    pub package_version: semver::Version,
    /// The latest released version of the package, as read from the crates-index.
    pub latest_release: Option<semver::Version>,
    /// The computed version, for example based on a user version bump or a computed version bump.
    pub desired_release: semver::Version,
}

impl Bump {
    pub(crate) fn next_release_changes_manifest(&self) -> bool {
        self.next_release > self.package_version
    }
    pub(crate) fn is_breaking(&self) -> bool {
        rhs_is_breaking_bump_for_lhs(&self.package_version, &self.next_release)
    }

    pub(crate) fn require_minor_release(&mut self) {
        let baseline = self.latest_release.as_ref().unwrap_or(&self.package_version);
        if self.next_release.major == baseline.major && self.next_release.minor <= baseline.minor {
            self.next_release.minor = baseline.minor + 1;
            self.next_release.patch = 0;
            self.next_release.pre = Prerelease::EMPTY;
            self.desired_release = self.desired_release.clone().max(self.next_release.clone());
        }
    }
}

pub(crate) fn bump_package_with_spec(
    package: &Package,
    bump_spec: BumpSpec,
    ctx: &Context,
    bump_when_needed: bool,
) -> anyhow::Result<Bump> {
    let mut v = package.version.clone();
    let package_version_must_be_breaking =
        !matches!(bump_spec, BumpSpec::Keep) && bump_major_minor_patch(&mut v, bump_spec);
    let desired_release = v;
    let (latest_release, next_release) = match ctx.crates_index.crate_(&package.name)? {
        Some(published_crate) => {
            let latest_release = semver::Version::parse(published_crate.highest_version().version())
                .expect("valid version in crate index");
            let next_release = if latest_release >= desired_release {
                desired_release.clone()
            } else {
                let mut next_release = desired_release.clone();
                if bump_when_needed && package.version > latest_release && desired_release != package.version {
                    if package_version_must_be_breaking {
                        if rhs_is_breaking_bump_for_lhs(&latest_release, &package.version) {
                            next_release = package.version.clone();
                        }
                    } else {
                        next_release = package.version.clone();
                    };
                }
                next_release
            };
            (Some(latest_release), next_release)
        }
        None => (
            None,
            if bump_when_needed {
                package.version.clone()
            } else {
                desired_release.clone()
            },
        ),
    };
    Ok(Bump {
        next_release,
        package_version: package.version.clone(),
        desired_release,
        latest_release,
    })
}

pub(crate) fn bump_package(
    package: &Package,
    ctx: &Context,
    bump_when_needed: bool,
    checks: &crate::api::Checks<'_>,
) -> anyhow::Result<Bump> {
    use anyhow::Context as _;
    use BumpSpec::*;

    let mut spec = select_publishee_bump_spec(&package.name, ctx);
    if matches!(spec, Auto) {
        let segments = crate::git::history::crate_ref_segments(
            package,
            ctx,
            ctx.history
                .as_ref()
                .context("Automatic version bumps require Git history")?,
            crate::git::history::SegmentScope::Unreleased,
        )?;
        assert_eq!(segments.len(), 1, "expected exactly one unreleased section");
        let history = &segments[0].history;
        spec = if history.is_empty() {
            Keep
        } else if !checks.checks_stable_api(package) && history.iter().any(|item| item.message.breaking) {
            if is_pre_release(&package.version) {
                Minor
            } else {
                Major
            }
        } else if !is_pre_release(&package.version) && history.iter().any(|item| item.message.kind == Some("feat")) {
            Minor
        } else {
            Patch
        };
    }
    bump_package_with_spec(package, spec, ctx, bump_when_needed)
}

pub(crate) fn is_pre_release(semver: &Version) -> bool {
    crate::utils::is_pre_release_version(semver)
}

pub(crate) fn rhs_is_breaking_bump_for_lhs(lhs: &Version, rhs: &Version) -> bool {
    rhs.major > lhs.major || (lhs.major == 0 && (rhs.minor > lhs.minor || (lhs.minor == 0 && rhs.patch > lhs.patch)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn experimental_minor_floor_uses_the_published_version() -> anyhow::Result<()> {
        for (manifest, candidate, expected) in [
            ("1.2.3", "1.2.4", "1.3.0"),
            ("1.2.4", "1.2.4", "1.3.0"),
            ("1.3.0", "1.3.0", "1.3.0"),
            ("2.0.0", "2.0.0", "2.0.0"),
            ("0.2.3", "0.2.4", "0.3.0"),
        ] {
            let mut bump = Bump {
                package_version: Version::parse(manifest)?,
                next_release: Version::parse(candidate)?,
                desired_release: Version::parse(candidate)?,
                latest_release: Some(Version::parse(if manifest.starts_with('0') {
                    "0.2.3"
                } else {
                    "1.2.3"
                })?),
            };
            bump.require_minor_release();
            assert_eq!(
                bump.next_release,
                Version::parse(expected)?,
                "experimental breaks start a new minor series without lowering stronger bumps"
            );
        }
        Ok(())
    }

    #[test]
    fn breaking_version_changes_follow_cargo_compatibility() -> anyhow::Result<()> {
        for (old, new, breaking) in [
            ("1.2.3", "1.3.0", false),
            ("1.2.3", "2.0.0", true),
            ("0.2.3", "0.3.0", true),
            ("0.2.3", "0.2.4", false),
            ("0.0.3", "0.0.4", true),
            ("1.2.3", "1.2.3", false),
        ] {
            assert_eq!(
                rhs_is_breaking_bump_for_lhs(&Version::parse(old)?, &Version::parse(new)?),
                breaking,
                "{old} -> {new} must follow Cargo's compatibility boundary"
            );
        }
        Ok(())
    }
}
