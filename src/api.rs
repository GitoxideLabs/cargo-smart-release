use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write,
    process::{Command, Stdio},
};

use anyhow::{bail, Context as _};
use cargo_metadata::{Dependency as CargoDependency, DependencyKind, Package, PackageId};
use cargo_smart_release_core::api_check::{ReleaseDependency, ReleaseRequest};
use serde_json::Value;

use crate::{
    command::parallel,
    traverse::Dependency,
    utils::{package_by_id, try_to_published_crate_and_new_version, workspace_package_by_dependency},
    Context,
};

struct Policy {
    command: Vec<String>,
    unstable_features: Vec<String>,
}

pub(crate) fn has_parallel_release(package: &Package, version: &semver::Version) -> bool {
    version.major > 0 && version.pre.is_empty() && package.features.contains_key("unstable")
}

struct CheckPackage<'meta> {
    package: &'meta Package,
    dependencies: Vec<&'meta Package>,
}

type CheckKey<'meta> = (&'meta PackageId, bool);
type SkippedChecks<'meta> = BTreeMap<CheckKey<'meta>, String>;

type CheckPlan<'meta> = (
    BTreeSet<&'meta PackageId>,
    BTreeSet<&'meta PackageId>,
    BTreeSet<CheckKey<'meta>>,
);
type RecoveryAlternative<'meta> = (
    SkippedChecks<'meta>,
    BTreeSet<&'meta PackageId>,
    BTreeSet<&'meta PackageId>,
);

/// A successful check bounds the stable API, not consumers of excluded features.
pub(crate) struct Checks<'meta> {
    policies: BTreeMap<&'meta PackageId, Policy>,
    check_order: Vec<CheckPackage<'meta>>,
    previously_compatible: BTreeSet<&'meta PackageId>,
    pub incompatible: BTreeSet<&'meta PackageId>,
    pub experimental_incompatible: BTreeSet<&'meta PackageId>,
    results: BTreeMap<String, anyhow::Result<bool>>,
    completed_rejections: BTreeMap<CheckKey<'meta>, Vec<ReleaseDependency>>,
    retried_rejections: BTreeSet<(CheckKey<'meta>, CheckPlan<'meta>)>,
    skipped: SkippedChecks<'meta>,
    plans: BTreeSet<CheckPlan<'meta>>,
    recovery_alternatives: Vec<RecoveryAlternative<'meta>>,
    skip_failed_api_checks: bool,
}

impl<'meta> Checks<'meta> {
    pub fn new(
        ctx: &'meta Context,
        allow_auto_publish_of_stable_crates: bool,
        skip_api_check: bool,
    ) -> anyhow::Result<Self> {
        let mut policies = BTreeMap::new();
        for id in &ctx.meta.workspace_members {
            let package = package_by_id(&ctx.meta, id);
            if let Some(policy) = Policy::from_package(package)
                .with_context(|| format!("Invalid smart-release metadata for '{}'", package.name))?
            {
                if package.publish.is_none()
                    && (package.version.major == 0
                        || allow_auto_publish_of_stable_crates
                        || ctx.crate_names.contains(&package.name))
                {
                    policies.insert(&package.id, policy);
                }
            }
        }
        let mut check_order = Vec::new();
        if !policies.is_empty() {
            let mut seen = BTreeSet::new();
            for package in ctx.meta.workspace_packages() {
                add_to_check_order(ctx, package, &mut seen, &mut check_order);
            }
        }
        Ok(Self {
            policies,
            check_order,
            previously_compatible: BTreeSet::new(),
            incompatible: BTreeSet::new(),
            experimental_incompatible: BTreeSet::new(),
            results: BTreeMap::new(),
            completed_rejections: BTreeMap::new(),
            retried_rejections: BTreeSet::new(),
            skipped: BTreeMap::new(),
            plans: BTreeSet::new(),
            recovery_alternatives: Vec::new(),
            skip_failed_api_checks: skip_api_check,
        })
    }

    pub fn is_boundary(&self, package: &Package) -> bool {
        self.checks_stable_api(package) && !self.incompatible.contains(&package.id)
    }

    pub fn checks_stable_api(&self, package: &Package) -> bool {
        self.has_policy(package) && !self.skipped.contains_key(&(&package.id, false))
    }

    pub fn skipped_stable_checks(&self) -> BTreeSet<&'meta PackageId> {
        self.skipped
            .keys()
            .filter_map(|&(id, experimental)| (!experimental).then_some(id))
            .collect()
    }

    pub fn requires_minor_release(&self, package: &Package) -> bool {
        self.experimental_incompatible.contains(&package.id) || self.skipped.contains_key(&(&package.id, true))
    }

    pub fn has_policy(&self, package: &Package) -> bool {
        self.policies.contains_key(&package.id)
    }

    pub fn uses_unstable(
        &self,
        consumer: &Package,
        dependency: &CargoDependency,
        package: &Package,
        parallel: bool,
    ) -> bool {
        let Some(policy) = self.policies.get(&package.id) else {
            return false;
        };
        uses_unstable(consumer, dependency, package, &policy.unstable_features, parallel)
    }

    /// Recheck changed candidate versions until no further API boundary is rejected.
    pub fn verify(&mut self, ctx: &Context, crates: &[Dependency<'meta>]) -> anyhow::Result<bool> {
        if self.policies.is_empty() {
            return Ok(false);
        }
        if self.skip_failed_api_checks && !self.plans.insert(self.check_plan()) {
            return self.try_recovery();
        }
        self.verify_plan(ctx, crates, false)
    }

    fn verify_plan(
        &mut self,
        ctx: &Context,
        crates: &[Dependency<'meta>],
        recheck_rejections: bool,
    ) -> anyhow::Result<bool> {
        let parallels = parallel::Plan::new(
            crates.iter().filter_map(try_to_published_crate_and_new_version),
            ctx,
            None,
        )?;
        let candidates: BTreeMap<_, _> = crates.iter().map(|dep| (&dep.package.id, dep)).collect();
        let dependencies: Vec<_> = ctx
            .meta
            .workspace_members
            .iter()
            .map(|id| {
                let package = package_by_id(&ctx.meta, id);
                let bump = candidates.get(id).and_then(|dep| dep.mode.version_adjustment_bump());
                let next_version = bump.map_or(&package.version, |bump| &bump.next_release);
                let latest = ctx.crates_index.crate_(&package.name)?;
                let baseline_version = latest
                    .as_ref()
                    .map(|krate| semver::Version::parse(krate.highest_version().version()))
                    .transpose()?
                    .unwrap_or_else(|| package.version.clone());
                Ok(ReleaseDependency {
                    name: package.name.to_string(),
                    current_version: package.version.clone(),
                    baseline_version: baseline_version.clone(),
                    next_version: next_version.clone(),
                    breaking: crate::version::rhs_is_breaking_bump_for_lhs(&baseline_version, next_version),
                    experimental_breaking: self.requires_minor_release(package),
                })
            })
            .collect::<anyhow::Result<_>>()?;
        let mut changed = false;
        let mut pending_bumps = BTreeSet::new();
        let mut recovered = Vec::new();
        // A fallback stays active if its bump makes the check inapplicable.
        let mut skipped = self.skipped.clone();
        let mut incomplete = BTreeMap::new();
        let mut recoverable_rejections = Vec::new();
        for CheckPackage {
            package,
            dependencies: edges,
        } in &self.check_order
        {
            // Defer consumers of pending bumps and recheck prior passes once the plan settles.
            if edges.iter().any(|dependency| pending_bumps.contains(&dependency.id))
                || (changed && self.previously_compatible.contains(&package.id))
            {
                pending_bumps.insert(&package.id);
                continue;
            }
            let Some(dep) = candidates.get(&package.id) else {
                continue;
            };
            let Some(policy) = self.policies.get(&package.id) else {
                continue;
            };
            let stable_rejected = self.incompatible.contains(&package.id);
            let experimental_rejected = self.experimental_incompatible.contains(&package.id);
            if (recheck_rejections && !stable_rejected && !experimental_rejected)
                || (!recheck_rejections && stable_rejected)
            {
                continue;
            }
            let latest = ctx.crates_index.crate_(&package.name)?;
            let baseline_version = latest
                .as_ref()
                .map(|krate| semver::Version::parse(krate.highest_version().version()))
                .transpose()?
                .unwrap_or_else(|| package.version.clone());
            let baseline_revision = crate::utils::release_tag_name(package, &baseline_version, &ctx.repo)?;
            let next_version = dep
                .mode
                .version_adjustment_bump()
                .map_or(&package.version, |bump| &bump.next_release);
            let parallel = has_parallel_release(package, next_version);
            let mut unstable_features = policy.unstable_features.clone();
            if parallel && !unstable_features.iter().any(|feature| feature == "unstable") {
                unstable_features.push("unstable".into());
            }
            let mut all_compatible = true;
            for experimental in [false, true] {
                let rejected = if experimental {
                    experimental_rejected
                } else {
                    stable_rejected
                };
                if (experimental && (parallel || stable_rejected)) || rejected != recheck_rejections {
                    continue;
                }
                let request = ReleaseRequest {
                    package: package.name.to_string(),
                    manifest_path: package.manifest_path.clone().into_std_path_buf(),
                    baseline_revision: baseline_revision.clone(),
                    baseline_version: Some(baseline_version.clone()),
                    unstable_features: unstable_features.clone(),
                    dependencies: routed_dependencies(
                        dependencies.clone(),
                        parallels.api_routes(package, ctx, experimental)?,
                        latest.as_ref().map(|entry| entry.highest_version()),
                    )?,
                    experimental,
                };
                let request_json = serde_json::to_string(&request)?;
                let result = self.results.entry(request_json.clone()).or_insert_with(|| {
                    log::info!(
                        "Checking {} API compatibility of '{}' against {} (experimental features: {})",
                        if experimental { "experimental" } else { "stable" },
                        package.name,
                        baseline_revision,
                        unstable_features.join(", ")
                    );
                    (|| {
                        let mut command = Command::new(&policy.command[0]);
                        command.args(&policy.command[1..]).current_dir(&ctx.root).stdin(Stdio::piped());
                        if let Some(target) = &ctx.rehearsal_target_dir {
                            command.env("CARGO_TARGET_DIR", target).env("CARGO_BUILD_BUILD_DIR", target);
                        }
                        let mut child = command.spawn().context("Could not start API checker")?;
                        let input_result = child
                            .stdin
                            .take()
                            .context("API checker stdin was not piped")?
                            .write_all(request_json.as_bytes());
                        let status = child.wait().context("Could not wait for API checker")?;
                        input_result.context("Could not send the API check request")?;
                        match status.code() {
                            Some(0) => Ok(true),
                            Some(10) => Ok(false),
                            _ => bail!(
                                "API checker for '{}' failed ({status}); expected exit 0 (compatible) or 10 (incompatible)",
                                package.name
                            ),
                        }
                    })().with_context(|| format!(
                        "API checker for '{}' could not complete against '{}'",
                        package.name,
                        baseline_revision
                    ))
                });
                let key = (&package.id, experimental);
                let compatible = match result {
                    Ok(compatible) => *compatible,
                    Err(_)
                        if !recheck_rejections
                            && self.skip_failed_api_checks
                            && self.completed_rejections.contains_key(&key) =>
                    {
                        false
                    }
                    Err(_) => {
                        all_compatible = false;
                        incomplete.insert(key, request_json);
                        continue;
                    }
                };
                let other_packages = || {
                    request
                        .dependencies
                        .iter()
                        .filter(|dependency| dependency.name != request.package)
                        .cloned()
                        .collect::<Vec<_>>()
                };
                if recheck_rejections {
                    if compatible
                        && self
                            .completed_rejections
                            .get(&key)
                            .is_some_and(|previous| *previous != other_packages())
                    {
                        recoverable_rejections.push(key);
                    }
                    continue;
                }
                if compatible {
                    let below_required_bump = if experimental {
                        (next_version.major, next_version.minor) == (baseline_version.major, baseline_version.minor)
                    } else {
                        !crate::version::rhs_is_breaking_bump_for_lhs(&baseline_version, next_version)
                    };
                    if below_required_bump {
                        self.completed_rejections.remove(&key);
                    }
                    if skipped.contains_key(&key) {
                        recovered.push(key);
                    }
                } else {
                    if result.is_ok() {
                        self.completed_rejections.insert(key, other_packages());
                    }
                    all_compatible = false;
                    skipped.remove(&key);
                    changed |= if experimental {
                        self.experimental_incompatible.insert(&package.id)
                    } else {
                        self.incompatible.insert(&package.id)
                    };
                    pending_bumps.insert(&package.id);
                    break;
                }
            }
            if !recheck_rejections {
                if all_compatible {
                    self.previously_compatible.insert(&package.id);
                } else {
                    self.previously_compatible.remove(&package.id);
                }
            }
        }
        if changed {
            self.skipped = skipped;
            return Ok(true);
        }
        if recheck_rejections && recoverable_rejections.into_iter().any(|key| self.retry_rejection(key)) {
            return Ok(true);
        }
        if !self.skip_failed_api_checks {
            if let Some(request) = incomplete.values().next() {
                if !recheck_rejections
                    && (!self.incompatible.is_empty() || !self.experimental_incompatible.is_empty())
                    && self.verify_plan(ctx, crates, true)?
                {
                    return Ok(true);
                }
                return self.results.remove(request).expect("cached incomplete check").context(
                    "If the old release cannot build (for example, missing forwarded Cargo features), and this release fixes it, manually review compatibility and retry cargo smart-release with --no-api-check. This only skips checks that cannot complete for this invocation and uses conservative version and dependency rules for them; completed compatibility and incompatibility verdicts are retained. Check the dry-run plan first; a failed build does not establish API compatibility."
                );
            }
        }
        if recheck_rejections {
            for ((id, experimental), request) in incomplete {
                let err = self.results[&request].as_ref().unwrap_err();
                log::warn!(
                    "Skipping incomplete final {} API check for '{}'; keeping the bump required by the earlier incompatibility: {err:#}",
                    if experimental { "experimental" } else { "stable" },
                    package_by_id(&ctx.meta, id).name
                );
            }
            return Ok(false);
        }
        for CheckPackage {
            package, dependencies, ..
        } in &self.check_order
        {
            if dependencies
                .iter()
                .any(|dependency| pending_bumps.contains(&dependency.id))
            {
                pending_bumps.insert(&package.id);
                continue;
            }
            // Try a package's minor fallback before assuming its stable API also breaks.
            let mut added_experimental = false;
            for experimental in [true, false] {
                let key = (&package.id, experimental);
                let Some(request) = incomplete.get(&key) else { continue };
                let new = !skipped.contains_key(&key);
                let err = format!("{:#}", self.results[request].as_ref().unwrap_err());
                if new && !experimental && added_experimental {
                    let mut alternative = skipped.clone();
                    alternative.remove(&(&package.id, true));
                    alternative.insert(key, err);
                    self.recovery_alternatives
                        .push((alternative, BTreeSet::new(), BTreeSet::new()));
                    continue;
                }
                skipped.insert(key, err);
                if new {
                    pending_bumps.insert(&package.id);
                    added_experimental = experimental;
                }
            }
        }
        // Try newly required fallbacks before withdrawing one that could be keeping a check buildable.
        if self.skipped.keys().ne(skipped.keys()) {
            let added = skipped.iter().filter(|(key, _)| !self.skipped.contains_key(key));
            if added.clone().count() > 1 {
                // One fallback can make the other incomplete checks pass.
                for (&key, reason) in added.rev() {
                    let mut alternative = self.skipped.clone();
                    alternative.insert(key, reason.clone());
                    self.recovery_alternatives
                        .push((alternative, BTreeSet::new(), BTreeSet::new()));
                }
            }
            self.apply_fallbacks(skipped);
            return Ok(true);
        }
        self.skipped = skipped;
        if !recovered.is_empty() {
            // Try stable recoveries first, retaining other candidates if this path cycles.
            recovered.sort_by_key(|&(_, experimental)| experimental);
            for key in recovered.into_iter().rev() {
                let mut alternative = self.skipped.clone();
                alternative.remove(&key);
                if !self.incompatible.is_empty() {
                    self.recovery_alternatives.push((
                        alternative.clone(),
                        self.incompatible.clone(),
                        self.experimental_incompatible.clone(),
                    ));
                }
                if !self.experimental_incompatible.is_empty() {
                    self.recovery_alternatives.push((
                        alternative.clone(),
                        BTreeSet::new(),
                        self.experimental_incompatible.clone(),
                    ));
                }
                self.recovery_alternatives
                    .push((alternative, BTreeSet::new(), BTreeSet::new()));
            }
            return self.try_recovery();
        }
        // A rejection sets a version floor. The final request must still be able to complete.
        if (!self.incompatible.is_empty() || !self.experimental_incompatible.is_empty())
            && self.verify_plan(ctx, crates, true)?
        {
            return Ok(true);
        }
        for id in &self.incompatible {
            log::info!(
                "Stable API of '{}' requires a breaking release",
                package_by_id(&ctx.meta, id).name
            );
        }
        for id in &self.experimental_incompatible {
            log::info!(
                "Experimental API of '{}' requires at least a minor release",
                package_by_id(&ctx.meta, id).name
            );
        }
        for (&(id, experimental), err) in &self.skipped {
            log::warn!(
                "Skipping incomplete {} API check for '{}'; using conservative version and dependency rules: {err}",
                if experimental { "experimental" } else { "stable" },
                package_by_id(&ctx.meta, id).name
            );
        }
        Ok(false)
    }

    fn check_plan(&self) -> CheckPlan<'meta> {
        (
            self.incompatible.clone(),
            self.experimental_incompatible.clone(),
            self.skipped.keys().copied().collect(),
        )
    }

    fn retry_rejection(&mut self, key: CheckKey<'meta>) -> bool {
        // A passing check after other packages changed can justify trying the lower candidate again.
        let original = self.check_plan();
        let mut reduced = original.clone();
        let (id, experimental) = key;
        if experimental {
            reduced.1.remove(id);
        } else {
            reduced.0.remove(id);
        }
        if self.plans.contains(&reduced) || !self.retried_rejections.insert((key, original.clone())) {
            return false;
        }
        self.plans.remove(&original);
        (self.incompatible, self.experimental_incompatible, _) = reduced;
        true
    }

    fn try_recovery(&mut self) -> anyhow::Result<bool> {
        while let Some((skipped, stable, experimental)) = self.recovery_alternatives.pop() {
            let plan = (stable, experimental, skipped.keys().copied().collect());
            if !self.plans.contains(&plan) {
                self.skipped = skipped;
                (self.incompatible, self.experimental_incompatible, _) = plan;
                return Ok(true);
            }
        }
        bail!("API checker failures did not settle on a release plan as proposed dependency versions changed");
    }

    fn apply_fallbacks(&mut self, skipped: SkippedChecks<'meta>) {
        // Verdicts from the old plan can change when a fallback changes dependency versions.
        self.skipped = skipped;
        self.incompatible.clear();
        self.experimental_incompatible.clear();
    }
}

fn workspace_dependencies<'a>(
    ctx: &'a Context,
    package: &'a Package,
) -> impl Iterator<Item = (&'a CargoDependency, &'a Package)> {
    package.dependencies.iter().filter_map(|edge| {
        let dependency = workspace_package_by_dependency(&ctx.meta, edge)?;
        Some((edge, dependency))
    })
}

fn reaches_package<'a>(
    ctx: &'a Context,
    package: &'a Package,
    target: &PackageId,
    seen: &mut BTreeSet<&'a PackageId>,
) -> bool {
    &package.id == target
        || (seen.insert(&package.id)
            && workspace_dependencies(ctx, package)
                .any(|(_, dependency)| reaches_package(ctx, dependency, target, seen)))
}

fn add_to_check_order<'a>(
    ctx: &'a Context,
    package: &'a Package,
    seen: &mut BTreeSet<&'a PackageId>,
    order: &mut Vec<CheckPackage<'a>>,
) {
    if seen.insert(&package.id) {
        let dependencies: Vec<_> = workspace_dependencies(ctx, package)
            .filter_map(|(edge, dependency)| {
                // Dev edges can inform a checker, but may not override a normal dependency's order.
                (edge.kind != DependencyKind::Development
                    || !reaches_package(ctx, dependency, &package.id, &mut BTreeSet::new()))
                .then_some(dependency)
            })
            .collect();
        for dependency in &dependencies {
            add_to_check_order(ctx, dependency, seen, order);
        }
        order.push(CheckPackage { package, dependencies });
    }
}

fn routed_dependencies(
    mut dependencies: Vec<ReleaseDependency>,
    routes: Vec<(&CargoDependency, Option<semver::Version>)>,
    baseline: Option<&crates_index::Version>,
) -> anyhow::Result<Vec<ReleaseDependency>> {
    for (edge, routed_version) in routes {
        let Some(dependency) = dependencies.iter_mut().find(|dependency| dependency.name == edge.name) else {
            continue;
        };
        let previous = baseline
            .into_iter()
            .flat_map(crates_index::Version::dependencies)
            .find(|previous| {
                previous.kind() == crates_index::DependencyKind::Normal
                    && previous.crate_name() == edge.name
                    && previous.name() == edge.rename.as_deref().unwrap_or(&edge.name)
                    && previous.target().and_then(|target| target.parse().ok()) == edge.target
            })
            .map(|previous| semver::VersionReq::parse(previous.requirement()))
            .transpose()?;
        let comparator = previous.as_ref().and_then(|req| req.comparators.first());
        let Some(version) = routed_version.or_else(|| {
            (dependency.next_version.major > 0 && comparator.is_some_and(|previous| previous.major == 0))
                .then(|| dependency.next_version.clone())
        }) else {
            continue;
        };
        let breaking = previous.as_ref().map_or_else(
            || {
                dependency.baseline_version.major > 0
                    || crate::version::rhs_is_breaking_bump_for_lhs(&dependency.baseline_version, &version)
            },
            |previous| !previous.matches(&version),
        );
        if dependency.next_version.major > 0 || breaking {
            if let Some(comparator) = comparator {
                dependency.baseline_version = semver::Version::new(
                    comparator.major,
                    comparator.minor.unwrap_or_default(),
                    comparator.patch.unwrap_or_default(),
                );
            }
            dependency.next_version = version;
            dependency.breaking = breaking;
        }
    }
    Ok(dependencies)
}

pub(crate) fn dependency_uses_unstable(
    consumer: &Package,
    dependency: &CargoDependency,
    package: &Package,
) -> anyhow::Result<bool> {
    Ok(Policy::from_package(package)?
        .is_some_and(|policy| uses_unstable(consumer, dependency, package, &policy.unstable_features, false)))
}

fn uses_unstable(
    consumer: &Package,
    dependency: &CargoDependency,
    package: &Package,
    unstable_features: &[String],
    parallel: bool,
) -> bool {
    if parallel {
        return parallel::requests_experimental(
            dependency,
            package,
            consumer.features.values().flatten().map(String::as_str),
        );
    }
    let dependency_name = dependency.rename.as_deref().unwrap_or(&dependency.name);
    let mut pending = dependency.features.clone();
    if dependency.uses_default_features {
        pending.push("default".into());
    }
    // Any consumer feature can expose unstable API, including optional forwarding.
    for feature in consumer.features.values().flatten() {
        if let Some((name, feature)) = feature.split_once('/') {
            if name.trim_end_matches('?') == dependency_name {
                pending.push(feature.into());
            }
        }
    }
    let mut seen = BTreeSet::new();
    while let Some(feature) = pending.pop() {
        if unstable_features.contains(&feature) {
            return true;
        }
        if seen.insert(feature.clone()) {
            if let Some(features) = package.features.get(&feature) {
                pending.extend(features.iter().cloned());
            }
        }
    }
    false
}

impl Policy {
    fn from_package(package: &Package) -> anyhow::Result<Option<Self>> {
        let Some(metadata) = package.metadata.get("smart-release") else {
            return Ok(None);
        };
        let metadata = metadata
            .as_object()
            .context("package.metadata.smart-release must be a table")?;
        for key in metadata.keys() {
            if ![
                "api-check",
                "unstable-features",
                "github-release",
                "unstable-stable-dependency",
            ]
            .contains(&key.as_str())
            {
                bail!("Unknown package.metadata.smart-release key '{key}'");
            }
        }
        if let Some(value) = metadata.get("github-release") {
            value
                .as_bool()
                .context("package.metadata.smart-release.github-release must be a boolean")?;
        }
        if let Some(value) = metadata.get("unstable-stable-dependency") {
            value
                .as_bool()
                .context("package.metadata.smart-release.unstable-stable-dependency must be a boolean")?;
        }
        let strings = |value: &Value| -> anyhow::Result<Vec<String>> {
            value
                .as_array()
                .context("Expected an array of strings")?
                .iter()
                .map(|value| value.as_str().map(str::to_owned).context("Expected a string"))
                .collect()
        };
        let mut unstable_features = metadata
            .get("unstable-features")
            .map(strings)
            .transpose()?
            .unwrap_or_default();
        for feature in &unstable_features {
            if !package.features.contains_key(feature) {
                bail!("Unknown unstable feature '{feature}' in '{}'", package.name);
            }
        }
        let Some(command) = metadata.get("api-check") else {
            if metadata.contains_key("unstable-features") && !package.features.contains_key("unstable") {
                bail!("unstable-features requires api-check or a parallel unstable release");
            }
            return Ok(None);
        };
        if has_parallel_release(package, &package.version)
            && !unstable_features.iter().any(|feature| feature == "unstable")
        {
            unstable_features.push("unstable".into());
        }
        let command = strings(command).context("Invalid api-check command")?;
        if command.first().is_none_or(String::is_empty) {
            bail!("api-check needs a nonempty executable name");
        }
        Ok(Some(Self {
            command,
            unstable_features,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_consumer_already_on_the_same_companion_series_stays_compatible() -> anyhow::Result<()> {
        let edge = serde_json::from_value::<CargoDependency>(serde_json::json!({
            "name": "api", "req": "^1.0", "kind": "normal", "optional": false,
            "uses_default_features": true, "features": [],
        }))?;
        let previous = serde_json::from_value::<crates_index::Version>(serde_json::json!({
            "name": "consumer", "vers": "1.2.3", "features": {}, "cksum": "0".repeat(64),
            "deps": [{ "name": "api", "req": "^0.3.0", "features": [], "optional": false, "default_features": true }],
        }))?;
        for (routed, breaking) in [(Some("0.3.1"), false), (Some("0.4.0"), true), (None, true)] {
            let dependencies = vec![ReleaseDependency {
                name: "api".into(),
                current_version: semver::Version::new(1, 0, 0),
                baseline_version: semver::Version::new(1, 0, 0),
                next_version: semver::Version::new(1, 0, 1),
                breaking: false,
                experimental_breaking: false,
            }];
            let planned = routed_dependencies(
                dependencies,
                vec![(&edge, routed.map(semver::Version::parse).transpose()?)],
                Some(&previous),
            )?;
            assert_eq!(planned[0].breaking, breaking, "published series ^0.3.0 vs. {routed:?}");
        }
        Ok(())
    }
}
