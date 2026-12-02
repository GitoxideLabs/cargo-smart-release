#[derive(clap::Parser)]
#[clap(subcommand_required = true)]
#[clap(disable_help_subcommand = true)]
#[clap(name = "cargo")]
#[clap(bin_name = "cargo")]
/// Release workspace crates fearlessly.
///
/// Use --execute to actually perform the operation.
pub struct Args {
    #[clap(subcommand)]
    pub subcommands: SubCommands,
}

#[derive(clap::Parser)]
pub enum SubCommands {
    /// Audit a crate's supported API or preview release-time compatibility checks.
    #[clap(name = "api-check", long_version = option_env!("CARGO_SMART_RELEASE_VERSION"))]
    ApiCheck(super::api_check::Args),
    #[clap(name = "smart-release", long_version = option_env!("CARGO_SMART_RELEASE_VERSION"))]
    /// Release workspace crates fearlessly.
    ///
    /// Use --execute to actually perform the operation.
    SmartRelease {
        /// Actually perform a release. Dry-run mode is the default
        #[clap(long, short = 'e', help_heading = Some("MAJOR"))]
        execute: bool,

        /// Refresh queried crates through the sparse HTTP index before selecting release versions.
        /// Actual crates.io publishes and stable auto-publishing refresh automatically.
        #[clap(long, short = 'u', help_heading = Some("MAJOR"))]
        update_crates_index: bool,

        /// Don't generate a changelog automatically or update existing ones. This is useful if a manual changelog
        /// is preferred or if its format strays to far from the suggestions on <https://keepachangelog.com>, making
        /// generated content impossible to properly integrate with what's there.
        #[clap(long, help_heading = Some("MAJOR"))]
        no_changelog: bool,

        /// Specify the kind of version bump you seek for the crate and potentially it's dependencies.
        ///
        /// Can be 'major', 'minor' or 'patch', 'keep' and 'auto'.
        /// With 'keep', the current version will be kept, useful if versions are specified by hand in the manifest.
        ///
        /// The default is 'auto', which derives the necessary information from the git commit history and occasional
        /// conventional messages.
        #[clap(long, short = 'b', help_heading = Some("MAJOR"))]
        bump: Option<String>,

        /// Specify the kind of version bump to apply to dependencies only.
        ///
        /// Can be 'major', 'minor' or 'patch', 'keep' and 'auto'.
        /// With 'keep', the current version will be kept, useful if versions are specified by hand in the manifest.
        ///
        /// The default is 'auto', which derives the necessary information from the git commit history and occasional
        /// conventional messages.
        #[clap(long, short = 'd', help_heading = Some("MAJOR"))]
        bump_dependencies: Option<String>,

        /// The name of the crates to be released, along with all of their dependencies if needed.
        ///
        /// Defaults to the top-level workspace crate if unset.
        crates: Vec<String>,

        /// Provide more detailed messages on the INFO log level in dry-run mode.
        ///
        /// Note --verbose is implied with --execute.
        #[clap(long, short = 'v', help_heading = Some("CUSTOMIZATION"))]
        verbose: bool,

        /// Also run 'cargo publish --dry-run' when the release preview reaches the publish step. This can show which
        /// local crates no longer build with the released versions of their workspace dependencies.
        #[clap(long, help_heading = Some("CUSTOMIZATION"))]
        dry_run_cargo_publish: bool,

        /// Publish the planned packages to a running local Cargo registry for end-to-end testing.
        /// The registry must have a loopback sparse index and publish API. The source checkout is left untouched.
        #[clap(long, value_name = "NAME", conflicts_with_all = ["execute", "dry_run_cargo_publish", "registry", "no_publish"], help_heading = Some("CUSTOMIZATION"))]
        dry_run_registry: Option<String>,

        /// Always bump versions as specified by --bump or --bump-dependencies even if this is not required
        /// to publish a new version to crates.io.
        ///
        /// For instance, if the currently set version is 1.0 and the latest published version is 0.5, while
        /// a minor version bump is specified like -b minor, 1.0 would be published instead of 1.1 unless this
        /// flag is set.
        #[clap(long, help_heading = Some("CUSTOMIZATION"))]
        no_bump_on_demand: bool,

        /// Do not create any GitHub releases from the most recent changelog release sections.
        #[clap(long, help_heading = Some("CHANGELOG"))]
        no_changelog_github_release: bool,

        /// Also create GitHub releases for namespaced workspace-crate tags.
        /// By default, only the crate at the Git repository root and crates with
        /// `package.metadata.smart-release.github-release = true` get GitHub releases.
        #[clap(long, conflicts_with = "no_changelog_github_release", help_heading = Some("CHANGELOG"))]
        changelog_github_release_for_namespaced_tags: bool,

        /// If changelogs are generated from git-conventional comments extracted from the commit history exclusively, publishes
        /// will fail as to give an opportunity to author at least a portion of the upcoming release.
        ///
        /// This flag allows generated notes that contain release information.
        /// Use --allow-empty-release-message to allow changelogs that contain only statistics.
        #[clap(long, help_heading = Some("CHANGELOG-EXPERT"))]
        allow_fully_generated_changelogs: bool,
        /// If changelogs have no message or release information at all, continue anyway.
        #[clap(long, help_heading = Some("CHANGELOG-EXPERT"))]
        allow_empty_release_message: bool,

        /// Do not generate links to commits and issues when writing the changelogs. This currently only works for GitHub.
        #[clap(long, help_heading = Some("CHANGELOG"))]
        no_changelog_links: bool,

        /// Omits these kinds of generated changelog content, values are 'clippy', 'commit-statistics' and 'commit-details'
        #[clap(long, help_heading = Some("CHANGELOG"))]
        changelog_without: Vec<String>,

        /// If unset, about-to-be changed changelogs will be previewed using 'bat', if available, and when executing.
        ///
        /// Use this flag to skip the preview.
        #[clap(long, help_heading = Some("CHANGELOG"))]
        no_changelog_preview: bool,

        /// Allow publishes to take place on a dirty working tree. Really not recommended alongside --execute.
        #[clap(long, help_heading = Some("EXPERT"))]
        allow_dirty: bool,

        /// Allow to also publish stable crates when discovering changed crates, bumping their version according to `-d <spec>`.
        #[clap(long, help_heading = Some("CUSTOMIZATION"))]
        auto_publish_of_stable_crates: bool,

        /// Use conservative version and dependency rules only for API checks that cannot complete.
        ///
        /// Use only after manually reviewing compatibility when an older release cannot build and this release fixes it.
        /// All checkers still run, and completed compatibility and incompatibility verdicts are retained.
        /// Incomplete experimental checks require at least a minor release. Without this flag, failures abort again.
        #[clap(long, help_heading = Some("EXPERT"))]
        no_api_check: bool,

        /// Do not force 0.X version requirements to be updated in dependent crates on patch update, forcing
        /// an update of the lower bound.
        ///
        /// It's best to look at this issue for a deeper understanding: <https://github.com/Byron/gitoxide/issues/194>
        #[clap(long, help_heading = Some("EXPERT"))]
        no_conservative_pre_release_version_handling: bool,

        /// Do not bump versions of dependent crates if the crates to be published indicate breaking changes with their semantic version.
        ///
        /// For details, it's best to look at <https://github.com/Byron/gitoxide/issues/192>
        #[clap(long, help_heading = Some("EXPERT"))]
        no_isolate_dependencies_from_breaking_changes: bool,

        /// Don't actually publish, but perform all other operations like manifest adjustments and tag creation.
        #[clap(long, help_heading = Some("CUSTOMIZATION"))]
        no_publish: bool,

        /// Don't create tags indicating the version numbers of all crates that are to be published after changing
        /// their manifests.
        #[clap(long, help_heading = Some("CUSTOMIZATION"))]
        no_tag: bool,

        /// Don't push tags and the HEAD branch after any successful run of `cargo publish`.
        #[clap(long, help_heading = Some("CUSTOMIZATION"))]
        no_push: bool,

        /// Do not take into consideration any dependencies of the crates to publish.
        ///
        /// This flag is useful when various `--skip-X` are specified in order to bump versions only, without publishing.
        #[clap(long, visible_alias = "only", help_heading = Some("CUSTOMIZATION"))]
        no_dependencies: bool,

        /// Alternative registry to publish to.
        #[clap(long, help_heading = Some("CUSTOMIZATION"))]
        registry: Option<String>,

        /// Build and package the crate for the given target triple when invoking `cargo publish`.
        ///
        /// This flag is forwarded to all `cargo publish` invocations, including dry runs.
        #[clap(long, help_heading = Some("CUSTOMIZATION"))]
        target: Option<String>,

        /// When invoking `cargo publish`, also mirror feature selection from `package.metadata.docs.rs`.
        ///
        /// Currently this forwards `features`, `all-features`, and `no-default-features`.
        #[clap(long, help_heading = Some("CUSTOMIZATION"))]
        publish_uses_docs_rs_metadata: bool,

        /// Pass --no-verify to 'cargo publish' which should only be a last resort when fixing up packages that
        /// otherwise wouldn't publish, but need to be publish to resolve the situation.
        #[clap(long, help_heading = Some("EXPERT"))]
        dangerously_pass_no_verify: bool,

        /// If set it will be allowed to publish crates with cycles to other workspace crates which are not published.
        ///
        /// Doing so causes repeated publishes to never stabilize, as one set of dependencies destabilizes another set.
        /// A possible fix is to bump version numbers of all crates in the set at once and publishing those who would
        /// depend on an unpublished version with "--no-validate".
        #[clap(long, help_heading = Some("EXPERT"))]
        ignore_instability: bool,

        /// Capitalize commit messages.
        #[clap(long, help_heading = Some("CHANGELOG"))]
        capitalize_commit: bool,

        /// Sign off commit messages.
        #[clap(long, help_heading = Some("CUSTOMIZATION"))]
        signoff: bool,

        /// Prefix to add to start of commit messages.
        ///
        /// Useful to enforce commits created for the release are conventional.
        #[clap(long, help_heading = Some("CUSTOMIZATION"))]
        commit_prefix: Option<String>,

        /// Run this command to format generated changelog Markdown, e.g. 'rumdl fmt --stdin'; it receives Markdown on stdin and returns it on stdout.
        ///
        /// Supports POSIX-style quoting, escaping, and leading environment assignments, without a shell or expansions.
        #[clap(long, help_heading = Some("CHANGELOG"))]
        formatter: Option<String>,
    },
    #[clap(name = "changelog", version = option_env!("CARGO_SMART_RELEASE_VERSION"))]
    /// Generate changelogs from commit histories, non-destructively.
    ///
    /// Use --write to actually write generated changelogs
    Changelog {
        /// Actually write the changelog to the respective files
        #[clap(long, short = 'w', help_heading = Some("MAJOR"))]
        write: bool,

        /// Actually write the changelog to the respective files, similar to --write, for consistency with 'smart-release'
        #[clap(long, short = 'e', help_heading = Some("MAJOR"))]
        execute: bool,

        /// omits these kinds of generated changelog content, values are 'clippy', 'commit-statistics' and 'commit-details'
        #[clap(long, help_heading = Some("CUSTOMIZATION"))]
        without: Vec<String>,

        /// Take into consideration any dependencies of the crates to generate the changelog for.
        ///
        /// This flag is useful if you plan to review and finalize changelogs before a smart-release, where dependencies
        /// are taken into consideration by default, instead of handling them one at a time.
        #[clap(long, visible_alias = "only", help_heading = Some("CUSTOMIZATION"))]
        no_dependencies: bool,

        /// The name of the crates to generate a changelog for.
        ///
        /// Defaults to the top-level workspace crate if unset.
        crates: Vec<String>,

        /// Allow changelog updates to take place on a dirty working tree when --write is set as well.
        ///
        /// For now this is not recommended as changelogs might be damaged beyond repair.
        #[clap(long, short = 'd', help_heading = Some("EXPERT"))]
        allow_dirty: bool,

        /// If --write is not set, 'bat' will be used (if available) to print the new changelog to stdout as preview. Use this flag
        /// to disable such behaviour.
        #[clap(long, help_heading = Some("CUSTOMIZATION"))]
        no_preview: bool,

        /// Do not generate links to commits and issues when writing the changelogs. This currently only works for GitHub.
        #[clap(long, help_heading = Some("CUSTOMIZATION"))]
        no_links: bool,

        /// Capitalize commit messages.
        #[clap(long, help_heading = Some("CUSTOMIZATION"))]
        capitalize_commit: bool,

        /// Run this command to format generated Markdown, e.g. 'rumdl fmt --stdin'; it receives Markdown on stdin and returns it on stdout.
        ///
        /// Supports POSIX-style quoting, escaping, and leading environment assignments, without a shell or expansions.
        #[clap(long, help_heading = Some("CUSTOMIZATION"))]
        formatter: Option<String>,
    },
}
