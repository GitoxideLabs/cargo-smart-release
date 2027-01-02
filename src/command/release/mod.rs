use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use anyhow::bail;

use crate::{
    changelog,
    changelog::{write::Linkables, Section},
    command::release::Options,
    traverse::{
        self, dependency,
        dependency::{ManifestAdjustment, VersionAdjustment},
        Dependency,
    },
    utils::{tag_name, try_to_published_crate_and_new_version, will, Program},
    version,
    version::BumpSpec,
};

mod cargo;
mod git;
mod github;
mod manifest;
mod rehearsal;
pub(crate) mod unstable;

pub(crate) struct Context {
    base: crate::Context,
    changelog_links: Linkables,
    directory: PathBuf,
}

impl Context {
    fn new(
        crate_names: Vec<String>,
        bump: BumpSpec,
        bump_dependencies: BumpSpec,
        changelog: bool,
        options: &Options,
        directory: &Path,
    ) -> anyhow::Result<Self> {
        let mut base = crate::Context::new_in(crate_names, changelog, bump, bump_dependencies, directory)?;
        let original_repo = if options.dry_run_registry.is_some() {
            base.rehearsal_target_dir = Some(base.root.join("target"));
            options
                .changelog_links
                .then(|| -> anyhow::Result<_> { Ok(gix::discover(std::env::current_dir()?)?) })
                .transpose()?
        } else {
            None
        };
        let changelog_links = if options.changelog_links {
            crate::git::remote_url(original_repo.as_ref().unwrap_or(&base.repo))?.map_or(Linkables::AsText, |url| {
                Linkables::AsLinks {
                    repository_url: url.into(),
                }
            })
        } else {
            Linkables::AsText
        };
        Ok(Context {
            base,
            changelog_links,
            directory: directory.to_path_buf(),
        })
    }
}

/// In order to try dealing with <https://github.com/sunng87/cargo-release/issues/224> and also to make workspace
/// releases more selective.
pub fn release(
    mut opts: Options,
    crates: Vec<String>,
    bump: BumpSpec,
    bump_dependencies: BumpSpec,
) -> anyhow::Result<()> {
    if opts.dry_run_cargo_publish && !opts.dry_run {
        bail!("The --dry-run-cargo-publish flag is only effective without --execute")
    }
    let directory = std::env::current_dir()?;
    if let Some(name) = opts.dry_run_registry.as_deref() {
        if !opts.dry_run || opts.dry_run_cargo_publish || opts.skip_publish || opts.registry.is_some() {
            bail!("A local registry rehearsal requires dry-run mode and its own publish destination");
        }
        let registry_config = rehearsal::registry_config(name)?;
        opts.skip_push = true;
        opts.allow_changelog_github_release = false;
        opts.preview = false;
        let (_checkout, directory) = rehearsal::checkout(&directory)?;
        return release_in_checkout(opts, crates, bump, bump_dependencies, &directory, Some(registry_config));
    }
    release_in_checkout(opts, crates, bump, bump_dependencies, &directory, None)
}

fn release_in_checkout(
    mut opts: Options,
    crates: Vec<String>,
    bump: BumpSpec,
    bump_dependencies: BumpSpec,
    directory: &Path,
    registry_config: Option<toml_edit::DocumentMut>,
) -> anyhow::Result<()> {
    if registry_config.is_none() && opts.registry.is_none() && !opts.skip_publish {
        opts.registry = cargo::default_registry()?;
    }
    let allow_changelog = if opts.changelog && opts.skip_tag {
        log::warn!("With --no-tag enabled, changelog generation will be disabled as it relies on tags to segment commit history.");
        false
    } else {
        opts.changelog
    };

    let ctx = Context::new(crates, bump, bump_dependencies, allow_changelog, &opts, directory)?;
    if !opts.dry_run && !opts.skip_push && !opts.skip_tag && ctx.base.repo.head()?.is_detached() {
        bail!("Cannot push a release from a detached HEAD. Check out a branch or pass --no-push.");
    }
    if should_update_crates_index(&opts) {
        log::info!("Updating crates-io index",);
        ctx.base.crates_index.update();
    } else if opts.bump_when_needed {
        log::warn!(
            "Consider running with --update-crates-index to assure bumping on demand uses the latest information"
        );
    }

    release_depth_first(ctx, opts, registry_config)?;
    Ok(())
}

fn should_update_crates_index(opts: &Options) -> bool {
    opts.update_crates_index
        || (opts.registry.as_deref().is_none_or(|registry| registry == "crates-io")
            && (opts.allow_auto_publish_of_stable_crates || (!opts.dry_run && !opts.skip_publish)))
}

impl From<Options> for traverse::Options {
    fn from(v: Options) -> Self {
        Self {
            allow_auto_publish_of_stable_crates: v.allow_auto_publish_of_stable_crates,
            skip_api_check: v.skip_api_check,
            bump_when_needed: v.bump_when_needed,
            isolate_dependencies_from_breaking_changes: v.isolate_dependencies_from_breaking_changes,
            traverse_graph: v.dependencies,
        }
    }
}

fn release_depth_first(
    ctx: Context,
    opts: Options,
    registry_config: Option<toml_edit::DocumentMut>,
) -> anyhow::Result<()> {
    if registry_config.is_none() && unstable::resume(&ctx.base, &ctx.directory, &opts)? {
        return Ok(());
    }
    let mut checks = crate::api::Checks::new(&ctx.base, opts.allow_auto_publish_of_stable_crates, opts.skip_api_check)?;
    let traversal = opts.clone().into();
    let crates = traverse::dependencies_with_checks(&ctx.base, traversal, &mut checks)?;
    let crates = traverse::assure_crates_index_is_uptodate(crates, &ctx.base, traversal, &mut checks)?;
    let stable_versions = stable_version_summary(&crates, &ctx.base, opts.dry_run, &checks)?;
    present_and_validate_dependencies(&crates, &ctx, opts.verbose, opts.dry_run)?;

    assure_working_tree_is_unchanged(&ctx.directory, &opts)?;
    let result = perform_release(&ctx, opts, &crates, registry_config);
    stable_versions.report();
    result
}

fn present_and_validate_dependencies(
    crates: &[Dependency<'_>],
    ctx: &Context,
    verbose: bool,
    dry_run: bool,
) -> anyhow::Result<()> {
    use dependency::Kind;
    let all_skipped: Vec<_> = crates
        .iter()
        .filter_map(|dep| match &dep.mode {
            dependency::Mode::NotForPublishing { reason, adjustment } => {
                Some((dep.package.name.as_str(), adjustment.is_some(), *reason))
            }
            _ => None,
        })
        .collect();
    let mut num_refused = 0;
    for (refused_crate, has_adjustment, _) in all_skipped
        .iter()
        .filter(|(name, _, _)| ctx.base.crate_names.iter().any(|n| n == *name))
    {
        num_refused += 1;
        log::warn!(
            "Refused to publish '{}' as {}.",
            refused_crate,
            has_adjustment
                .then(|| "only a manifest change is needed")
                .unwrap_or("as it didn't change")
        );
    }

    let no_requested_crate_will_publish = num_refused == ctx.base.crate_names.len();
    let no_crate_being_published_message = "No provided crate is actually eligible for publishing.";
    if no_requested_crate_will_publish && !verbose {
        bail!(
            "{} Use --verbose to see the release plan nonetheless.",
            no_crate_being_published_message
        )
    }

    let skipped = all_skipped
        .iter()
        .filter_map(|(name, has_adjustment, reason)| (!has_adjustment).then_some((*name, reason)))
        .collect::<Vec<_>>();
    if !skipped.is_empty() {
        let skipped_len = skipped.len();
        let mut crates_by_reason: Vec<_> = skipped
            .into_iter()
            .fold(BTreeMap::<_, Vec<_>>::default(), |mut acc, (name, reason)| {
                acc.entry(*reason).or_default().push(name);
                acc
            })
            .into_iter()
            .collect();
        crates_by_reason.sort_by_key(|(k, _)| *k);

        let (level, hint) = skipped_dependency_notice(
            crates_by_reason
                .iter()
                .any(|(reason, _)| *reason == dependency::NoPublishReason::DeniedAutopublishOfProductionCrate),
        );
        log::log!(
            level,
            "Will not publish or alter {} dependent crate{}: {}{}",
            skipped_len,
            if skipped_len != 1 { "s" } else { "" },
            crates_by_reason
                .into_iter()
                .map(|(key, names)| format!(
                    "{} = {}",
                    key,
                    names.iter().map(|n| format!("'{n}'")).collect::<Vec<_>>().join(", ")
                ))
                .collect::<Vec<_>>()
                .join(", "),
            hint,
        );
    }

    if all_skipped.len() == crates.len() {
        bail!("There is no crate eligible for publishing.");
    }

    let mut error = false;
    for dep in crates {
        let (bump_spec, kind) = match dep.kind {
            Kind::UserSelection => (ctx.base.bump, "provided"),
            Kind::DependencyOrDependentOfUserSelection => (ctx.base.bump_dependencies, "dependent"),
        };
        match &dep.mode {
            dependency::Mode::ToBePublished { adjustment } => {
                let (bump, breaking_dependencies) = match adjustment {
                    VersionAdjustment::Breakage {
                        bump,
                        causing_dependency_names,
                        ..
                    } => (bump, Some(causing_dependency_names)),
                    VersionAdjustment::Changed { bump, .. } => (bump, None),
                };
                if let Some(latest_release) = bump
                    .latest_release
                    .as_ref()
                    .and_then(|lr| (*lr >= bump.next_release).then_some(lr))
                {
                    let bump_flag = match dep.kind {
                        Kind::UserSelection => "--bump <level>",
                        Kind::DependencyOrDependentOfUserSelection => "--bump-dependencies <level>",
                    };
                    if bump.next_release == bump.package_version {
                        log::error!(
                            "'{}' is unchanged. Consider using {} along with --no-bump-on-demand to force a version change.",
                            dep.package.name,
                            bump_flag
                        );
                    } else {
                        log::error!(
                            "Latest published version of '{}' is {}, the new version is {}. Consider using {} or update the index with --update-crates-index.",
                            dep.package.name,
                            latest_release,
                            bump.next_release,
                            bump_flag
                        );
                    }
                    error = true;
                }
                if bump.next_release > dep.package.version {
                    log::info!(
                        "{} {}-bump {} package '{}' from {} to {} for publishing{}{}{}",
                        will(dry_run),
                        bump_spec,
                        kind,
                        dep.package.name,
                        dep.package.version,
                        bump.next_release,
                        bump.latest_release
                            .as_ref()
                            .and_then(|latest_release| {
                                (dep.package.version != *latest_release)
                                    .then(|| format!(", {latest_release} on crates.io"))
                            })
                            .unwrap_or_default(),
                        breaking_dependencies
                            .map(|causes| format!(
                                ", for SAFETY due to breaking package{} {}",
                                if causes.len() == 1 { "" } else { "s" },
                                causes.iter().map(|n| format!("'{n}'")).collect::<Vec<_>>().join(", ")
                            ))
                            .unwrap_or_default(),
                        if bump.next_release == bump.desired_release {
                            "".into()
                        } else {
                            format!(", ignoring computed version {}", bump.desired_release)
                        },
                    );
                } else if bump.desired_release != dep.package.version {
                    log::info!(
                        "Manifest version of {} package '{}' at {} is sufficient{}, ignoring computed version {}",
                        kind,
                        dep.package.name,
                        dep.package.version,
                        bump.latest_release.as_ref().map_or_else(
                            || ", creating a new release 🎉".into(),
                            |latest_release| format!(" to succeed latest released version {latest_release}")
                        ),
                        bump.desired_release
                    );
                };
            }
            dependency::Mode::NotForPublishing { .. } => {}
        }
    }

    {
        let affected_crates_by_cause = crates
            .iter()
            .filter_map(|dep| match &dep.mode {
                dependency::Mode::NotForPublishing {
                    adjustment:
                        Some(ManifestAdjustment::Version(VersionAdjustment::Breakage {
                            bump,
                            causing_dependency_names,
                            ..
                        })),
                    ..
                }
                | dependency::Mode::ToBePublished {
                    adjustment:
                        VersionAdjustment::Breakage {
                            bump,
                            causing_dependency_names,
                            ..
                        },
                } => Some((dep, bump, causing_dependency_names)),
                _ => None,
            })
            .fold(
                Vec::new(),
                |mut acc: Vec<(&str, Vec<(&str, &version::Bump)>)>, (dep, bump, causing_names)| {
                    for name in causing_names {
                        match acc.iter_mut().find(|(k, _v)| k == name) {
                            Some((_k, deps)) => deps.push((dep.package.name.as_str(), bump)),
                            None => acc.push((name, vec![(dep.package.name.as_str(), bump)])),
                        }
                    }
                    acc
                },
            );
        for (cause, deps_and_bumps) in affected_crates_by_cause {
            let plural_s = if deps_and_bumps.len() != 1 { "s" } else { "" };
            log::info!(
                "{} adjust {} manifest version{} due to breaking change in '{}': {}",
                will(dry_run),
                deps_and_bumps.len(),
                plural_s,
                cause,
                deps_and_bumps
                    .into_iter()
                    .map(|(dep_name, bump)| format!("'{}' {} ➡ {}", dep_name, bump.package_version, bump.next_release))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
    }

    {
        let crate_names_for_manifest_updates = crates
            .iter()
            .filter(|d| {
                matches!(
                    d.mode,
                    dependency::Mode::NotForPublishing {
                        adjustment: Some(ManifestAdjustment::DueToDependencyChange),
                        ..
                    }
                )
            })
            .map(|d| d.package.name.as_str())
            .collect::<Vec<_>>();
        if !crate_names_for_manifest_updates.is_empty() {
            let plural_s = if crate_names_for_manifest_updates.len() > 1 {
                "s"
            } else {
                Default::default()
            };
            log::info!(
                "{} adjust version constraints in manifest{} of {} package{} as direct dependencies are changing: {}",
                will(dry_run),
                plural_s,
                crate_names_for_manifest_updates.len(),
                plural_s,
                crate_names_for_manifest_updates.join(", ")
            );
        }
    }

    if error {
        bail!("Aborting due to previous error(s)");
    } else {
        if no_requested_crate_will_publish {
            bail!(no_crate_being_published_message)
        }
        Ok(())
    }
}

#[derive(Default)]
struct StableVersionSummary {
    versions: Vec<String>,
    major_bumps: Vec<String>,
}

impl StableVersionSummary {
    fn report(&self) {
        if !self.versions.is_empty() {
            log::info!(
                "Stable crate version summary (release plan):\n{}",
                self.versions.join("\n")
            );
        }
        if !self.major_bumps.is_empty() {
            log::warn!(
                "MAJOR VERSION BUMPS FOR STABLE CRATES:\n{}",
                self.major_bumps.join("\n")
            );
        }
    }
}

fn stable_version_summary(
    crates: &[Dependency<'_>],
    ctx: &crate::Context,
    dry_run: bool,
    checks: &crate::api::Checks<'_>,
) -> anyhow::Result<StableVersionSummary> {
    let mut summary = StableVersionSummary::default();
    let mut entries = Vec::new();
    for dep in crates.iter().filter(|dep| dep.package.version.major >= 1) {
        let (adjustment, manifest_only) = match &dep.mode {
            dependency::Mode::ToBePublished { adjustment } => (adjustment, false),
            dependency::Mode::NotForPublishing {
                adjustment: Some(ManifestAdjustment::Version(adjustment)),
                ..
            } => (adjustment, true),
            _ => continue,
        };
        let bump = adjustment.bump();
        let baseline = bump
            .latest_release
            .as_ref()
            .filter(|version| version.major >= 1)
            .unwrap_or(&bump.package_version);
        let entry = format!("  '{}' {baseline} -> {}", dep.package.name, bump.next_release);
        let summary_entry = if manifest_only {
            format!("{entry} (manifest only)")
        } else {
            entry.clone()
        };
        summary.versions.push(summary_entry.clone());
        if !version::rhs_is_breaking_bump_for_lhs(baseline, &bump.next_release) {
            continue;
        }
        summary.major_bumps.push(summary_entry);

        let mut reasons = Vec::new();
        if let VersionAdjustment::Breakage {
            causing_dependency_names,
            ..
        } = adjustment
        {
            for name in causing_dependency_names {
                reasons.push(if name == "API compatibility check" {
                    "API compatibility check reported an incompatible stable API".into()
                } else {
                    format!("conservative safety bump due to breaking dependency '{name}'")
                });
            }
        }
        let bump_spec = version::select_publishee_bump_spec(&dep.package.name, ctx);
        if matches!(bump_spec, BumpSpec::Auto) && !checks.checks_stable_api(dep.package) {
            if let Some(history) = &ctx.history {
                for segment in crate::git::history::crate_ref_segments(
                    dep.package,
                    ctx,
                    history,
                    crate::git::history::SegmentScope::Unreleased,
                )? {
                    for item in segment.history.iter().filter(|item| item.message.breaking) {
                        reasons.push(format!(
                            "breaking commit {}: {}{}",
                            item.id,
                            item.message.title,
                            item.message
                                .breaking_description
                                .as_ref()
                                .map(|description| format!(" ({description})"))
                                .unwrap_or_default(),
                        ));
                    }
                }
            }
        } else if matches!(bump_spec, BumpSpec::Major) && bump.next_release_changes_manifest() {
            let flag = match dep.kind {
                dependency::Kind::UserSelection => "--bump",
                dependency::Kind::DependencyOrDependentOfUserSelection => "--bump-dependencies",
            };
            reasons.push(format!("requested {flag} major"));
        }
        if bump.package_version != *baseline {
            reasons.push(format!(
                "manifest version {} already differs from latest published version {baseline}",
                bump.package_version
            ));
        }
        let action = if manifest_only { "manifest only" } else { "publish" };
        entries.push(format!("{entry} ({action}): {}", reasons.join("; ")));
    }
    if !entries.is_empty() {
        log::warn!(
            "Stable-crate breaking-change report: {} affect {} stable crate{}\n{}",
            will(dry_run),
            entries.len(),
            if entries.len() == 1 { "" } else { "s" },
            entries.join("\n")
        );
    }
    Ok(summary)
}

fn skipped_dependency_notice(has_denied_stable_crate: bool) -> (log::Level, &'static str) {
    if has_denied_stable_crate {
        (
            log::Level::Warn,
            ". Pass --auto-publish-of-stable-crates to publish changed stable dependencies.",
        )
    } else {
        (log::Level::Info, "")
    }
}

fn assure_working_tree_is_unchanged(directory: &Path, options: &Options) -> anyhow::Result<()> {
    if !options.allow_dirty {
        if let Err(err) = crate::git::assure_clean_working_tree(directory) {
            if options.dry_run {
                log::warn!("The working tree has changes which will prevent a release with --execute unless --allow-dirty is also specified. The latter isn't recommended.")
            } else {
                return Err(err);
            }
        }
    }
    Ok(())
}

fn perform_release(
    ctx: &Context,
    options: Options,
    crates: &[Dependency<'_>],
    mut registry_config: Option<toml_edit::DocumentMut>,
) -> anyhow::Result<()> {
    let unstable = if options.skip_publish {
        unstable::Plan::default()
    } else {
        unstable::Plan::new(
            crates.iter().filter_map(try_to_published_crate_and_new_version),
            &ctx.base,
            Some(&options),
        )?
    };
    let publishees = unstable.publish_order(
        crates
            .iter()
            .filter_map(try_to_published_crate_and_new_version)
            .collect(),
        &ctx.base,
        &options,
    )?;
    let Some(manifest::Outcome {
        commit_id,
        section_by_package: release_section_by_publishee,
    }) = manifest::edit_version_and_fixup_dependent_crates_and_handle_changelog(crates, options.clone(), ctx)?
    else {
        return Ok(());
    };

    let github_release_enabled = |package: &cargo_metadata::Package| {
        options.allow_changelog_github_release
            && (options.changelog_github_release_for_namespaced_tags
                || package.metadata["smart-release"]["github-release"].as_bool() == Some(true)
                || crate::utils::tag_prefix(package, &ctx.base.repo).is_none())
    };
    let should_publish_to_github = crates
        .iter()
        .filter_map(try_to_published_crate_and_new_version)
        .any(|(package, _)| github_release_enabled(package))
        && if Program::named("gh").found {
            true
        } else {
            log::warn!("To create github releases, please install the 'gh' program and try again");
            false
        };
    let mut tag_names = Vec::new();
    let mut companions = Vec::new();
    let mut successful_publishees_and_version = Vec::<(&cargo_metadata::Package, &semver::Version)>::new();
    let mut publish_err = None;
    let prevent_default_members = ctx.base.meta.workspace_members.len() > 1;
    let staging = tempfile::tempdir()?;
    let staged = publishees
        .into_iter()
        .map(|(package, version)| {
            let paths = if options.skip_publish {
                None
            } else {
                unstable.stage(package, version, &ctx.base, &options, staging.path())?
            };
            Ok((package, version, paths))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let prepared = staged
        .iter()
        .filter_map(|(package, stable, paths)| {
            let manifest = paths.as_ref()?.1.as_deref()?;
            Some(unstable::Companion {
                package,
                stable,
                companion: unstable.companion(package)?,
                manifest,
            })
        })
        .collect::<Vec<_>>();
    let companion_commit = if registry_config.is_some() {
        None
    } else {
        unstable::prepare_source(&prepared, commit_id, &ctx.base, &options)?
    };
    let companion_checkout = companion_commit
        .map(|commit| {
            let path = staging.path().join("companion-source");
            unstable::checkout_source(commit, &path)?;
            Ok::<_, anyhow::Error>(path)
        })
        .transpose()?;
    let publish_config = if let Some(config) = &registry_config {
        let path = staging.path().join("registry.toml");
        std::fs::write(&path, config.to_string())?;
        Some(cargo::PublishConfig {
            path,
            rehearsal_home: Some(rehearsal::CargoHome::new(staging.path().join("cargo-home"))?),
        })
    } else if options.dry_run_cargo_publish {
        cargo::dry_run_patches(
            staging.path(),
            staged.iter().flat_map(|(package, _, paths)| {
                paths.iter().flat_map(|(stable, companion)| {
                    std::iter::once(stable)
                        .chain(companion)
                        .map(|path| (*package, path.as_path()))
                })
            }),
        )?
        .map(|path| cargo::PublishConfig {
            path,
            rehearsal_home: None,
        })
    } else {
        None
    };
    let mut previous: Option<(&cargo_metadata::Package, &semver::Version)> = None;
    'publish: for (publishee, new_version, paths) in &staged {
        let stable_manifest = paths
            .as_ref()
            .map_or(publishee.manifest_path.as_std_path(), |(path, _)| path);
        let companion = paths
            .as_ref()
            .and_then(|(_, path)| path.as_deref())
            .zip(unstable.companion(publishee));
        for (manifest, version, experimental) in [(stable_manifest, *new_version, false)]
            .into_iter()
            .chain(companion.map(|(path, version)| (path, version, true)))
        {
            if let Some((crate_, version)) = previous {
                if let Err(err) = wait_for_release(&crate_.name, version, &ctx.base.crates_index, options.clone()) {
                    log::warn!(
                        "Failed to wait for crates-index update - trying to publish '{} v{}' anyway: {}.",
                        publishee.name,
                        new_version,
                        err
                    );
                }
            }

            let checkout_manifest = companion_checkout
                .as_ref()
                .filter(|_| experimental)
                .map(|root| unstable::source_manifest(&ctx.base, publishee).map(|manifest| root.join(manifest)))
                .transpose()?;
            if registry_config.is_some() {
                log::info!("Publishing rehearsal package '{} v{version}'", publishee.name);
            }
            if let Err(err) = cargo::publish_crate(
                publishee,
                checkout_manifest.as_deref().unwrap_or(manifest),
                &ctx.directory,
                experimental,
                paths.is_none() && prevent_default_members,
                publish_config.as_ref(),
                options.clone(),
            ) {
                publish_err = Some(if registry_config.is_some() {
                    err.context(format!(
                        "Rehearsal upload of '{} v{version}' failed. Any previous uploads remain in the local registry",
                        publishee.name
                    ))
                } else {
                    err
                });
                break 'publish;
            }
            if let Some(config) = &mut registry_config {
                // Published crates.io dependencies can reach a rehearsal crate through their own dependency graph.
                rehearsal::patch_dependency(
                    config,
                    options.dry_run_registry.as_deref().expect("rehearsal registry"),
                    publishee.name.as_str(),
                    version,
                );
                std::fs::write(
                    &publish_config.as_ref().expect("rehearsal config").path,
                    config.to_string(),
                )?;
                continue;
            }
            previous = Some((*publishee, version));
            if experimental {
                companions.push(unstable::Companion {
                    package: publishee,
                    stable: new_version,
                    companion: version,
                    manifest,
                });
                continue;
            }
            successful_publishees_and_version.push((publishee, new_version));
            let notes = release_section_by_publishee
                .get(&publishee.name.as_str())
                .and_then(|s| section_to_string(s, WriteMode::Tag, options.capitalize_commit));
            match git::create_version_tag(publishee, version, commit_id, notes, &ctx.base, options.clone()) {
                Ok(tag_name) => tag_names.extend(tag_name),
                Err(err) => {
                    publish_err = Some(err);
                    break 'publish;
                }
            }
        }
    }
    if let Some(config) = registry_config {
        if let Some(err) = publish_err {
            return Err(err);
        }
        eprintln!("Merge the printed Cargo configuration into the consumer's .cargo/config.toml to use the rehearsal packages.");
        println!("{config}");
        return Ok(());
    }
    for companion in companions {
        match unstable::create_tag(&companion, companion_commit, &ctx.base, options.clone()) {
            Ok(tag) => tag_names.extend(tag),
            Err(err) if publish_err.is_some() => log::error!("Could not tag '{}': {err:#}", companion.package.name),
            Err(err) => publish_err = Some(err),
        }
    }
    git::push_tags_and_head(&ctx.base.repo, &tag_names, options.clone())?;
    if should_publish_to_github {
        for (publishee, new_version) in successful_publishees_and_version {
            if !github_release_enabled(publishee) {
                continue;
            }
            release_section_by_publishee
                .get(&publishee.name.as_str())
                .and_then(|s| section_to_string(s, WriteMode::GitHubRelease, options.capitalize_commit))
                .map(|release_notes| {
                    github::create_release(publishee, new_version, &release_notes, options.clone(), &ctx.base)
                })
                .transpose()?;
        }
    }

    publish_err.map_or(Ok(()), Err)
}

fn wait_for_release(
    crate_name: &str,
    crate_version: &semver::Version,
    index: &crate::crates_index::Index,
    Options {
        dry_run,
        dry_run_cargo_publish,
        skip_publish,
        registry,
        ..
    }: Options,
) -> anyhow::Result<()> {
    if skip_publish
        || dry_run
        || dry_run_cargo_publish
        || registry.as_deref().is_some_and(|registry| registry != "crates-io")
    {
        return Ok(());
    }
    let timeout = std::time::Duration::from_secs(60);
    let start = std::time::Instant::now();
    let sleep_time = std::time::Duration::from_secs(1);
    let crate_version = crate_version.to_string();

    log::info!("Waiting for '{} v{}' to arrive in index…", crate_name, crate_version);
    let mut attempt = 0;
    while start.elapsed() < timeout {
        attempt += 1;
        log::trace!("Querying sparse index for '{crate_name}'…");
        if index.fetch_crate(crate_name)?.is_some_and(|krate| {
            krate
                .versions()
                .iter()
                .rev()
                .any(|version| version.version() == crate_version)
        }) {
            return Ok(());
        }

        std::thread::sleep(sleep_time);
        log::info!("attempt {attempt}");
    }
    bail!("Timed out waiting for '{crate_name} v{crate_version}' to arrive in the crates.io index")
}

enum WriteMode {
    Tag,
    GitHubRelease,
}

fn section_to_string(section: &Section, mode: WriteMode, capitalize_commit: bool) -> Option<String> {
    let mut b = String::new();
    section
        .write_to(
            &mut b,
            &Linkables::AsText,
            match mode {
                WriteMode::Tag => changelog::write::Components::empty(),
                WriteMode::GitHubRelease => changelog::write::Components::DETAIL_TAGS,
            },
            capitalize_commit,
        )
        .ok()
        .map(|_| b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::changelog::section::segment;

    fn options(dry_run: bool, skip_publish: bool, update_crates_index: bool) -> Options {
        Options {
            dry_run,
            allow_dirty: false,
            ignore_instability: false,
            skip_publish,
            dry_run_cargo_publish: false,
            dry_run_registry: None,
            conservative_pre_release_version_handling: true,
            no_verify: false,
            skip_tag: false,
            allow_auto_publish_of_stable_crates: false,
            skip_api_check: false,
            update_crates_index,
            bump_when_needed: true,
            verbose: false,
            skip_push: false,
            dependencies: true,
            isolate_dependencies_from_breaking_changes: true,
            changelog: true,
            preview: true,
            generator_segments: segment::Selection::empty(),
            allow_fully_generated_changelogs: false,
            allow_empty_release_message: false,
            changelog_links: true,
            allow_changelog_github_release: true,
            changelog_github_release_for_namespaced_tags: false,
            capitalize_commit: false,
            registry: None,
            target: None,
            publish_uses_docs_rs_metadata: false,
            signoff: false,
            commit_prefix: None,
            formatter: None,
        }
    }

    #[test]
    fn updates_crates_index_for_actual_crates_io_publish() {
        assert!(should_update_crates_index(&options(false, false, false)));
    }

    #[test]
    fn respects_explicit_update_crates_index_without_actual_publish() {
        assert!(should_update_crates_index(&options(true, true, true)));
    }

    #[test]
    fn does_not_force_update_for_dry_run_or_no_publish() {
        assert!(!should_update_crates_index(&options(true, false, false)));
        assert!(!should_update_crates_index(&options(false, true, false)));
    }

    #[test]
    fn does_not_force_update_when_publishing_to_alternative_registry() {
        let mut options = options(false, false, false);
        options.registry = Some("private".into());

        assert!(!should_update_crates_index(&options));
    }

    #[test]
    fn updates_crates_index_for_auto_publishing_stable_crates() {
        let mut options = options(true, false, false);
        options.allow_auto_publish_of_stable_crates = true;

        assert!(should_update_crates_index(&options));
    }

    #[test]
    fn denied_stable_dependencies_warn_with_a_remedy() {
        assert_eq!(
            skipped_dependency_notice(true),
            (
                log::Level::Warn,
                ". Pass --auto-publish-of-stable-crates to publish changed stable dependencies.",
            )
        );
    }
}
