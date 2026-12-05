//! Module handling the execution of cargo for various operations.
//!
//! See [`install_all`] in order to install configured packages.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::{env, fs, io, iter, thread};

use clap::ColorChoice;
use color_eyre::Section;
use color_eyre::eyre::{self, Result, WrapErr, eyre};
use semver::Version;
use serde::Deserialize;
use tempfile::TempDir;

use crate::cli::BinstallChoice;
use crate::config::DetailedPackageReq;

/// Installs a package, by running `cargo install` passing the `name`, `version`
/// and requested `features`, and returns the exit code of the process, if any.
///
/// The launched process' path is determined using the `$CARGO` environment
/// variable as it is set by Cargo when it calls an external subcommand's
/// corresponding program. See the [Cargo reference] for more details.
///
/// [Cargo reference]: https://doc.rust-lang.org/cargo/reference/external-tools.html#custom-subcommands
#[expect(
    clippy::too_many_lines,
    reason = "This is just a long list of options to apply."
)]
fn install(
    pkg_name: &str,
    pkg_req: &DetailedPackageReq,
    force: bool,
    dry_run: bool,
    target: Option<&str>,
    color: ColorChoice,
    verbosity: i8,
) -> Result<()> {
    let mut cmd = Command::new(env_var()?);

    if !pkg_req.environment.is_empty() {
        cmd.envs(&pkg_req.environment);
        log::trace!("Environment set: {:#?}", pkg_req.environment);
    }

    cmd.args(["--color", &color.to_string()]);
    add_verbosity_arg(&mut cmd, verbosity);
    cmd.args(["install", "--version", &pkg_req.version.to_string()]);

    if !pkg_req.default_features {
        cmd.arg("--no-default-features");
        log::trace!("`--no-default-features` arg added.");
    }

    if pkg_req.all_features {
        cmd.arg("--all-features");
        log::trace!("`--all-features` arg added.");
    }

    if !pkg_req.features.is_empty() {
        cmd.arg("--features").arg(pkg_req.features.join(","));
        log::trace!("`--features` arg added.");
    }

    if let Some(target) = target {
        cmd.args(["--target", target]);
        log::trace!("`--target {target}` args added.");
    }

    if let Some(index) = pkg_req.index.as_deref() {
        cmd.args(["--index", index]);
        log::trace!("`--index {index}` args added.");
    }

    if let Some(registry) = pkg_req.registry.as_deref() {
        cmd.args(["--registry", registry]);
        log::trace!("`--registry {registry}` args added.");
    }

    if let Some(git) = pkg_req.git.as_deref() {
        cmd.args(["--git", git]);
        log::trace!("`--git {git}` args added.");
    }

    if let Some(branch) = pkg_req.branch.as_deref() {
        cmd.args(["--branch", branch]);
        log::trace!("`--branch {branch}` args added.");
    }

    if let Some(tag) = pkg_req.tag.as_deref() {
        cmd.args(["--tag", tag]);
        log::trace!("`--tag {tag}` args added.");
    }

    if let Some(rev) = pkg_req.rev.as_deref() {
        cmd.args(["--rev", rev]);
        log::trace!("`--rev {rev}` args added.");
    }

    if let Some(path) = pkg_req.path.as_deref() {
        cmd.args(["--path", path]);
        log::trace!("`--path {path}` args added.");
    }

    for bin in &pkg_req.bins {
        cmd.args(["--bin", bin]);
        log::trace!("`--bin {bin}` args added.");
    }

    if pkg_req.all_bins {
        cmd.arg("--bins");
        log::trace!("`--bins` arg added.");
    }

    for example in &pkg_req.examples {
        cmd.args(["--example", example]);
        log::trace!("`--example {example}` args added.");
    }

    if pkg_req.all_examples {
        cmd.arg("--examples");
        log::trace!("`--examples` arg added.");
    }

    if pkg_req.ignore_rust_version {
        cmd.arg("--ignore-rust-version");
        log::trace!("`--ignore-rust-version` arg added.");
    }

    if force {
        cmd.arg("--force");
        log::trace!("`--force` arg added.");
    }

    if pkg_req.frozen {
        cmd.arg("--frozen");
        log::trace!("`--frozen` arg added.");
    }

    if pkg_req.locked {
        cmd.arg("--locked");
        log::trace!("`--locked` arg added.");
    }

    if pkg_req.offline {
        cmd.arg("--offline");
        log::trace!("`--offline` arg added.");
    }

    // This should be kept here: after all other options and before the `--`.
    if !pkg_req.extra_arguments.is_empty() {
        cmd.args(&pkg_req.extra_arguments);
        log::trace!("Extra arguments added: {:#?}", pkg_req.extra_arguments);
    }

    cmd.args(["--", pkg_name]);
    log_cmd(&cmd);

    // Keep it as late as possible for fidelity.
    if dry_run {
        // TODO: Pass `--dry-run` when stabilized.
        log::warn!("Dry run: would have run `cargo install` for `{pkg_name}`.");
        log::info!("Bump verbosity if additional details are desired.");
        // TODO: check status here as well when passing `--dry-run`.
        Ok(())
    } else {
        let status = cmd
            .status()
            .wrap_err("Failed to execute Cargo.")
            .note(
                "This can happen for many reasons, but it should not happen easily at this point.",
            )
            .suggestion("Read the underlying error message.")?;
        status.success().then_some(()).ok_or_else(|| {
            eyre!("Cargo process finished unsuccessfully: {status}")
                .note("This can happen for many reasons.")
                .suggestion("Read Cargo's output.")
        })
    }
}

/// Adds the adequate verbosity argument to the given Cargo [`Command`].
fn add_verbosity_arg(cmd: &mut Command, verbosity: i8) {
    match verbosity.cmp(&0) {
        Ordering::Greater => {
            let opt = iter::once('-')
                .chain(iter::repeat_n('v', verbosity.try_into().unwrap()))
                .collect::<String>();
            cmd.arg(&opt);
            log::trace!("`{opt}` arg added.");
        }
        Ordering::Less => {
            cmd.arg("-q");
            log::trace!("`-q` arg added.");
        }
        Ordering::Equal => {}
    }
}

/// Equivalent of [`install`] using `cargo-binstall` as a backend.
fn binstall(
    pkg_name: &str,
    pkg_req: &DetailedPackageReq,
    force: bool,
    dry_run: bool,
    target: Option<&str>,
    verbosity: i8,
) -> Result<()> {
    let mut cmd = Command::new(env_var()?);
    // The tool emits to stdout by default and does not have an option to
    // control that while only stderr is used here, so redirect instead.
    cmd.stdout(io::stderr());

    // Do the same regarding the custom environment variables and extra
    // arguments: the backends are exclusive for a package, so this should not
    // be too confusing, hopefully.
    if !pkg_req.environment.is_empty() {
        cmd.envs(&pkg_req.environment);
        log::trace!("Environment set: {:#?}", pkg_req.environment);
    }

    cmd.args([
        // What we want here.
        "binstall",
        // Telemetry is optional.
        "--disable-telemetry",
        // Non-interactive by design for now.
        "--no-confirm",
        // Also apply the verbosity.
        "--log-level",
        match verbosity {
            i8::MIN..=-3 => "off",
            -2 => "error",
            -1 => "warn",
            0 | 1 => "info",
            2 => "debug",
            3..=i8::MAX => "trace",
        },
        // The package version to install.
        "--version",
        &pkg_req.version.to_string(),
    ]);

    if let Some(target) = target {
        cmd.args(["--targets", target]);
        log::trace!("`--targets {target}` args added.");
    }

    for bin in &pkg_req.bins {
        cmd.args(["--bin", bin]);
        log::trace!("`--bin {bin}` args added.");
    }

    if let Some(index) = pkg_req.index.as_deref() {
        cmd.args(["--index", index]);
        log::trace!("`--index {index}` args added.");
    }

    if let Some(registry) = pkg_req.registry.as_deref() {
        cmd.args(["--registry", registry]);
        log::trace!("`--registry {registry}` args added.");
    }

    if let Some(git) = pkg_req.git.as_deref() {
        cmd.args(["--git", git]);
        log::trace!("`--git {git}` args added.");
    }

    if force {
        cmd.arg("--force");
        log::trace!("`--force` arg added.");
    }

    if dry_run {
        cmd.arg("--dry-run");
        log::trace!("`--dry-run` arg added.");
        log::warn!("Dry run enabled in call to `cargo binstall` for `{pkg_name}`.");
        log::info!("Bump verbosity if additional details are desired.");
    }

    if pkg_req.locked {
        cmd.arg("--locked");
        log::trace!("`--locked` arg added.");
    }

    // This should be kept here: after all other options and before the `--`.
    if !pkg_req.extra_arguments.is_empty() {
        cmd.args(&pkg_req.extra_arguments);
        log::trace!("Extra arguments added: {:#?}", pkg_req.extra_arguments);
    }

    // Synchronize any new arguments added here with the
    // `pkg_req_is_compatible_with_binstall` function below.
    cmd.args(["--", pkg_name]);
    log_cmd(&cmd);

    let status = cmd
        .status()
        .wrap_err("Failed to execute Cargo.")
        .note("This can happen for many reasons, but it should not happen easily at this point.")
        .suggestion("Read the underlying error message.")?;
    status.success().then_some(()).ok_or_else(|| {
        eyre!("Cargo-Binstall process finished unsuccessfully: {status}")
            .note("This can happen for many reasons.")
            .suggestion("Read Cargo-Binstall's output.")
    })
}

/// Returns whether all of the given package requirement's set options will
/// indeed be passed onto `cargo-binstall` or if some of them will be ignored.
///
///  * `true`: fully compatible, all options passed;
///  * `false`: some options would be skipped;
fn pkg_req_is_compatible_with_binstall(pkg_req: &DetailedPackageReq) -> bool {
    // Full destructuring to avoid forgetting to update this function.
    let DetailedPackageReq {
        version: _,
        default_features,
        all_features,
        features,
        index: _,
        registry: _,
        git: _,
        branch,
        tag,
        rev,
        path,
        bins: _,
        all_bins,
        examples,
        all_examples,
        force: _,
        ignore_rust_version,
        frozen,
        locked: _,
        offline,
        extra_arguments: _,
        environment: _,
        skip_check: _,
        no_fail_fast: _,
        target: _,
        binstall: _,
    } = pkg_req;
    // Work by double negation: not incompatible.
    !(!*default_features
        || *all_features
        || !features.is_empty()
        || branch.is_some()
        || tag.is_some()
        || rev.is_some()
        || path.is_some()
        || *all_bins
        || !examples.is_empty()
        || *all_examples
        || *ignore_rust_version
        || *frozen
        || *offline)
}

/// Heuristically determines whether `cargo-binstall` is installed or not.
///
/// Currently, it first tries to see if it is among the installed packages if
/// they have been retrieved previously, and tries to call the program directly
/// with some additional validation if not.
fn binstall_is_available(installed: &BTreeSet<String>) -> bool {
    // When `--skip-check` is used.
    let res = if installed.is_empty() {
        binstall_version()
            .inspect(|ver| log::debug!("cargo-binstall successfully reports: {ver:?}"))
            .inspect_err(|err| log::debug!("cargo-binstall automatic detection failed: {err:?}"))
            .is_ok()
    } else {
        installed.contains("cargo-binstall")
    };

    log::debug!(
        "Considering cargo-binstall as {}available.",
        if res { "" } else { "not " },
    );
    res
}

/// Calls `cargo-binstall -V` and parses the returned version.
fn binstall_version() -> Result<Version> {
    let out = Command::new(env_var()?)
        .env_clear()
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .args(["binstall", "-V"])
        .output()
        .wrap_err("Failed to execute Cargo.")
        .note("This can happen for many reasons, but it should not happen easily at this point.")
        .suggestion("Read the underlying error message.")?;

    if out.status.success() {
        String::from_utf8(out.stdout)
            .wrap_err("`cargo binstall -V` succeeded but returned a non-UTF8 output.")
            .note("This is rather unexpected.")
            .suggestion("Run it yourself to see if it behaves correctly.")?
            .trim_end()
            .parse()
            .wrap_err("`cargo binstall -V` succeeded but returned something else than a version.")
            .note("This is rather unexpected.")
            .suggestion("Run it yourself to see if it behaves correctly.")
    } else {
        Err(eyre!("Cargo or `cargo binstall` failed.")
            .note("This can simply be because it is not installed.")
            .suggestion("Install and run it yourself to see if it behaves correctly."))
    }
}

/// Runs `cargo install` or `binstall` for the given package depending on the
/// current Cargo-wise environment and specified choice strategy, with priority
/// for `binstall` when in auto mode.
#[expect(clippy::too_many_arguments, reason = "Plumbing.")]
fn install_one(
    installed: &BTreeSet<String>,
    pkg_name: &str,
    pkg_req: &DetailedPackageReq,
    force: bool,
    dry_run: bool,
    target: Option<&str>,
    binstall: BinstallChoice,
    color: ColorChoice,
    verbosity: i8,
) -> Result<()> {
    // HACK: disable the auto mode under testing to easily avoid bothersome
    // hacks and maintenance there in order to avoid failing when the tool is
    // installed locally compared to current CI. Tests targeting binstall have
    // to explicitly enable the feature through the `always` setting.
    if binstall == BinstallChoice::Always
        || binstall == BinstallChoice::Auto
            && !context_seems_testing(false)
            && binstall_is_available(installed)
    {
        // See #31: avoid using Binstall in cases where incompatible arguments
        // would not be forwarded but still be important for overall success.
        if binstall == BinstallChoice::Always || pkg_req_is_compatible_with_binstall(pkg_req) {
            log::debug!("Using `cargo-binstall` as the installation method.");
            return self::binstall(pkg_name, pkg_req, force, dry_run, target, verbosity);
        }

        log::warn!(
            "`{pkg_name}` has some ignored incompatible options set, not using \
             `cargo-binstall` for it; see the documentation for more details.",
        );
    }

    log::debug!("Using `cargo install` as the installation method.");
    install(pkg_name, pkg_req, force, dry_run, target, color, verbosity)
}

/// Runs `cargo install` or `binstall` for all packages listed in the given
/// user configuration and returns a per-package installation report.
///
/// Returns `Ok(report)` when `no_fail_fast` is `true`, otherwise `Err(err)` of
/// the first error `err` encountered.
#[expect(clippy::too_many_arguments, reason = "Plumbing.")]
pub fn install_all(
    packages: &BTreeMap<String, DetailedPackageReq>,
    installed: &BTreeSet<String>,
    no_fail_fast: bool,
    force: bool,
    dry_run: bool,
    target: Option<&str>,
    binstall: BinstallChoice,
    color: ColorChoice,
    verbosity: i8,
) -> Result<InstallReport> {
    // Returned installation report.
    let mut rep = BTreeMap::new();
    // Aggregation of errors when `no_fail_fast` is enabled.
    let mut err_rep = None::<eyre::Report>;

    for (pkg_name, pkg) in packages {
        let is_installed = installed.contains(pkg_name);
        log::info!(
            "{}ing `{pkg_name}`...",
            if is_installed { "Updat" } else { "Install" }
        );

        if let Err(err) = install_one(
            installed,
            pkg_name,
            pkg,
            force || pkg.force,
            dry_run,
            pkg.target.as_deref().or(target),
            // FIXME: this lets the per-package configuration have precedence
            // over the global defaults, but over the CLI as well; optionals
            // should be introduced in order to re-order things properly
            // instead.
            pkg.binstall.unwrap_or(binstall),
            color,
            verbosity,
        )
        .inspect(|()| {
            rep.insert(
                pkg_name.clone(),
                if is_installed {
                    InstallStatus::Updated
                } else {
                    InstallStatus::Installed
                },
            );
        })
        .wrap_err_with(|| {
            rep.insert(pkg_name.clone(), InstallStatus::Failed);
            format!(
                "Failed to {} {pkg_name:?}.",
                if is_installed { "update" } else { "install" }
            )
        }) {
            if no_fail_fast || pkg.no_fail_fast {
                // Can't use `Option::map_or` for ownership reasons.
                err_rep = Some(match err_rep {
                    Some(err_rep) => err_rep.wrap_err(err),
                    None => err,
                });
            } else {
                return Err(err.suggestion(
                    "Use `ship --no-fail-fast` to ignore this and continue on with other packages.",
                ));
            }
        }
    }

    Ok(InstallReport {
        package_statuses: rep,
        error_report: err_rep,
    })
}

/// Result of [`install_all`].
#[must_use]
#[derive(Debug)]
pub struct InstallReport {
    /// Installation status per package name.
    pub package_statuses: BTreeMap<String, InstallStatus>,
    /// Aggregation of errors to bubble up.
    pub error_report: Option<eyre::Report>,
}

/// Result of [`install`] for some package.
#[derive(Debug)]
pub enum InstallStatus {
    /// The package was newly installed with success.
    Installed,
    /// The package was successfully updated, replacing a previous version.
    Updated,
    /// The package failed to install or update.
    Failed,
}

/// Runs `cargo uninstall` with the given package name.
fn uninstall(pkg_name: &str, dry_run: bool, color: ColorChoice, verbosity: i8) -> Result<()> {
    let mut cmd = Command::new(env_var()?);
    cmd.args(["--color", &color.to_string()]);
    add_verbosity_arg(&mut cmd, verbosity);
    cmd.args(["uninstall", "--", pkg_name]);
    log_cmd(&cmd);

    if dry_run {
        log::warn!("Dry run: would have run `cargo uninstall` for `{pkg_name}`.");
        log::info!("Bump verbosity if additional details are desired.");
        return Ok(());
    }

    let status = cmd
        .status()
        .wrap_err("Failed to execute Cargo.")
        .note("This can happen for many reasons, but it should not happen easily at this point.")
        .suggestion("Read the underlying error message.")?;
    status.success().then_some(()).ok_or_else(|| {
        eyre!("Cargo process finished unsuccessfully: {status}")
            .note("This can happen for many reasons.")
            .suggestion("Read Cargo's output.")
    })
}

/// Uninstalls all the packages given by name.
pub fn uninstall_all(
    pkg_names: impl IntoIterator<Item = impl AsRef<str>>,
    no_fail_fast: bool,
    dry_run: bool,
    color: ColorChoice,
    verbosity: i8,
) -> Result<()> {
    // Aggregation of errors when `no_fail_fast` is enabled.
    let mut err_rep = None::<eyre::Report>;

    for pkg_name in pkg_names {
        let pkg_name = pkg_name.as_ref();
        log::info!("Uninstalling {pkg_name:?}...");

        if let Err(err) = uninstall(pkg_name, dry_run, color, verbosity)
            .wrap_err_with(|| format!("Failed to uninstall {pkg_name:?}."))
        {
            if no_fail_fast {
                err_rep = Some(match err_rep {
                    Some(err_rep) => err_rep.wrap_err(err),
                    None => err,
                });
            } else {
                return Err(err.suggestion(
                    "Use `-k/--no-fail-fast` to ignore this and continue on with other packages.",
                ));
            }
        }
    }

    err_rep.map_or(Ok(()), Err)
}

/// Resolves the latest available versions of the given packages compatible
/// with the specified version requirements.
///
/// This is a fan-out fan-in parallelization of [`resolve_latest_version`].
pub fn resolve_latest_versions(
    pkgs: &[(&str, &DetailedPackageReq)],
) -> Result<BTreeMap<String, Version>> {
    log::info!("Fetching latest package versions...");
    let rust_edition =
        latest_rust_edition().wrap_err("Failed to determine the latest available Rust edition.")?;
    let rust_version =
        current_rust_version().wrap_err("Failed to determine the current Rust version.")?;

    log::debug!("Starting resolution threads...");
    thread::scope(|thread_scope| {
        let mut threads = Vec::new();
        let mut vers = BTreeMap::new();

        for (pkg_name, pkg_req) in pkgs {
            threads.push(
                thread_scope.spawn(|| {
                    resolve_latest_version(pkg_name, pkg_req, rust_edition, &rust_version)
                }),
            );
        }

        log::debug!("Waiting for each resolution thread to finish...");
        for ((pkg_name, _), thread) in pkgs.iter().zip(threads) {
            vers.insert(
                (*pkg_name).to_owned(),
                thread
                    .join()
                    // Bubble panics up.
                    .unwrap()
                    .wrap_err_with(|| format!("The resolution thread for {pkg_name:?} failed."))
                    .suggestion(
                        "Use `ship --no-fail-fast` to ignore this and continue \
                         on with other packages.",
                    )?,
            );
        }

        Ok(vers)
    })
}

/// Resolves the latest available version of the given package compatible with
/// the specified version requirement.
///
/// This employs a series of hacks in order to obtain, most notably creating a
/// temporary crate specifying the specified package requirement.
fn resolve_latest_version(
    pkg_name: &str,
    pkg_req: &DetailedPackageReq,
    rust_edition: u16,
    rust_version: &str,
) -> Result<Version> {
    let tmp_dir = TempDir::with_prefix(clap::crate_name!())
        .wrap_err("Failed to create a temporary directory.")
        .note("This can happen for many reasons, but it should not happen easily at this point.")
        .suggestion("Read the underlying error message.")?;

    fs::write(
        tmp_dir.path().join("Cargo.toml"),
        temporary_crate_manifest(pkg_name, pkg_req, rust_edition, rust_version),
    )
    .wrap_err("Failed to write a file to a temporary directory.")
    .note("This can happen for many reasons, but it should not happen easily at this point.")
    .suggestion("Read the underlying error message.")?;

    let mut cmd = Command::new(env_var()?);
    cmd.arg("generate-lockfile");
    cmd.current_dir(tmp_dir.path());
    log_cmd(&cmd);
    let out = cmd
        .output()
        .wrap_err("Failed to execute Cargo.")
        .note("This can happen for many reasons, but it should not happen easily at this point.")
        .suggestion("Read the underlying error message.")?;
    out.status.success().then_some(()).ok_or_else(|| {
        eyre!(
            "Command failed with status: {:#?} and stderr: {:#?}.",
            out.status,
            String::from_utf8(out.stderr),
        )
        .note("This can happen for many reasons.")
        .suggestion("Read Cargo's output.")
    })?;

    let lockfile_contents = String::from_utf8(
        fs::read(tmp_dir.path().join("Cargo.lock"))
            .wrap_err("Failed to read a temporary crate's `Cargo.lock`.")
            .note(
                "This can happen for many reasons, but it should not happen easily at this point.",
            )
            .suggestion("Read the underlying error message.")?,
    )
    .wrap_err("The temporary crate's `Cargo.lock` is not valid UTF-8.")
    .note("This can happen for many reasons, but it should not happen easily at this point.")
    .suggestion("Read the underlying error message.")?;
    log::trace!("Read lockfile contents: {lockfile_contents:?}");

    let lockfile = toml::from_str::<'_, Lockfile>(&lockfile_contents)
        .wrap_err("Failed to parse a temporary crate's `Cargo.lock`.")
        .note("This really should not happen.")
        .suggestion(crate::OPEN_ISSUE_MSG)?;
    log::debug!("Parsed lockfile: {lockfile:#?}");

    lockfile
        .packages
        .into_iter()
        .find_map(|pkg| pkg.name.eq(pkg_name).then_some(pkg.version))
        .ok_or_else(|| {
            eyre!(
                "The temporary crate's generated lockfile does not contain the requested package."
            )
            .note("This really should not happen.")
            .suggestion(crate::OPEN_ISSUE_MSG)
        })
}

/// Returns the contents of a `Cargo.toml` file for resolving the given
/// package's latest version, with respect to the specified constraints.
fn temporary_crate_manifest(
    pkg_name: &str,
    pkg_req: &DetailedPackageReq,
    rust_edition: u16,
    rust_version: &str,
) -> String {
    format!(
        "
            [package]
            name = '__tmp__'
            edition = '{rust_edition}'
            {cond_rust_version}
            [lib]
            path = ''
            [dependencies.'{pkg_name}']
            version = '{pkg_req_ver}'
            default-features = {pkg_req_def_feats}
            features = {pkg_req_feats:?}
            {cond_pkg_registry}
            {cond_pkg_path}
            {cond_pkg_git}
            {cond_pkg_branch}
            {cond_pkg_tag}
            {cond_pkg_rev}
        ",
        cond_rust_version = if pkg_req.ignore_rust_version {
            String::new()
        } else {
            format!("rust-version = '{rust_version}'")
        },
        pkg_req_def_feats = pkg_req.default_features,
        pkg_req_feats = pkg_req.features,
        pkg_req_ver = pkg_req.version,
        cond_pkg_registry = pkg_req
            .registry
            .as_ref()
            .map_or_default(|r| format!("registry = '{r}'")),
        cond_pkg_path = pkg_req
            .path
            .as_ref()
            .map_or_default(|p| format!("path = '{p}'")),
        cond_pkg_git = pkg_req
            .git
            .as_ref()
            .map_or_default(|g| format!("git = '{g}'")),
        cond_pkg_branch = pkg_req
            .branch
            .as_ref()
            .map_or_default(|b| format!("branch = '{b}'")),
        cond_pkg_tag = pkg_req
            .tag
            .as_ref()
            .map_or_default(|t| format!("tag = '{t}'")),
        cond_pkg_rev = pkg_req
            .rev
            .as_ref()
            .map_or_default(|r| format!("rev = '{r}'")),
    )
}

/// The partial contents of a `Cargo.lock` file.
#[derive(Deserialize, Debug)]
struct Lockfile {
    #[serde(rename = "package")]
    packages: Vec<LockfilePackage>,
}

/// A partial package entry in [`Lockfile`].
#[derive(Deserialize, Debug)]
struct LockfilePackage {
    name: String,
    version: Version,
}

/// Extracts and parses the latest available Rust edition from Cargo output.
fn latest_rust_edition() -> Result<u16> {
    let mut cmd = Command::new(env_var()?);
    cmd.args(["new", "--help"]);
    // Avoid line wraps.
    cmd.env("COLUMNS", "1000");
    // Avoid coloring pollution.
    cmd.env("CARGO_TERM_COLOR", "never");

    log_cmd(&cmd);
    let out = cmd
        .output()
        .wrap_err("Failed to execute Cargo.")
        .note("This can happen for many reasons, but it should not happen easily at this point.")
        .suggestion("Read the underlying error message.")?;
    out.status.success().then_some(()).ok_or_else(|| {
        eyre!(
            "Command failed with status: {:#?} and stderr: {:#?}.",
            out.status,
            String::from_utf8(out.stderr),
        )
        .note("This can happen for many reasons.")
        .suggestion("Read Cargo's output.")
    })?;

    let out_str = String::from_utf8(out.stdout)
        .wrap_err("Failed to decode the standard output.")
        .note("This really should not happen.")
        .suggestion(crate::OPEN_ISSUE_MSG)?;
    log::trace!("Got: {out_str:#?}.");

    out_str
        .lines()
        .find(|l| l.starts_with("      --edition <YEAR>"))
        .ok_or_else(|| eyre!("`cargo new --help` does not contain an entry for `--edition`."))
        .note("This really should not happen.")
        .suggestion(crate::OPEN_ISSUE_MSG)?
        .strip_suffix("]")
        .ok_or_else(|| eyre!("`cargo new --help`'s entry for `--edition` does not end with `]`."))
        .note("This really should not happen.")
        .suggestion(crate::OPEN_ISSUE_MSG)?
        .rsplit(": ")
        .next()
        .ok_or_else(|| eyre!("`cargo new --help`'s entry for `--edition` does not contain `: `."))
        .note("This really should not happen.")
        .suggestion(crate::OPEN_ISSUE_MSG)?
        .rsplit(", ")
        .next()
        .ok_or_else(|| eyre!("`cargo new --help`'s entry for `--edition` does not contain `, `."))
        .note("This really should not happen.")
        .suggestion(crate::OPEN_ISSUE_MSG)?
        .parse()
        .wrap_err("Failed to parse the extracted Rust edition year string.")
        .note("This really should not happen.")
        .suggestion(crate::OPEN_ISSUE_MSG)
}

/// Extracts and parses the current Rust version from Cargo output.
fn current_rust_version() -> Result<String> {
    let mut cmd = Command::new(env_var()?);
    cmd.args(["--version", "--verbose"]);

    log_cmd(&cmd);
    let out = cmd
        .output()
        .wrap_err("Failed to execute Cargo.")
        .note("This can happen for many reasons, but it should not happen easily at this point.")
        .suggestion("Read the underlying error message.")?;
    out.status.success().then_some(()).ok_or_else(|| {
        eyre!(
            "Command failed with status: {:#?} and stderr: {:#?}.",
            out.status,
            String::from_utf8(out.stderr),
        )
        .note("This can happen for many reasons.")
        .suggestion("Read Cargo's output.")
    })?;

    let out_str = String::from_utf8(out.stdout)
        .wrap_err("Failed to decode the standard output.")
        .note("This really should not happen.")
        .suggestion(crate::OPEN_ISSUE_MSG)?;
    log::trace!("Got: {out_str:#?}.");

    out_str
        .lines()
        .find_map(|l| l.strip_prefix("release: "))
        .ok_or_else(|| eyre!("`cargo -Vv` does not contain an entry for `release: `."))
        .note("This really should not happen.")
        .suggestion(crate::OPEN_ISSUE_MSG)
        .map(ToOwned::to_owned)
}

/// Runs `cargo config get` with the given configuration key and returns the
/// collected string value.
pub fn config_get(key: &str) -> Result<String> {
    let mut cmd = Command::new(env_var()?);
    // HACK: get access to nightly features.
    // FIXME: remove when `config` gets stabilized.
    cmd.env("RUSTC_BOOTSTRAP", "1");
    cmd.args([
        "--color=never",
        "-Zunstable-options",
        "config",
        "get",
        "--format=json-value",
        "--",
        key,
    ]);

    log_cmd(&cmd);
    let out = cmd
        .output()
        .wrap_err("Failed to execute Cargo.")
        .note("This can happen for many reasons, but it should not happen easily at this point.")
        .suggestion("Read the underlying error message.")?;
    out.status.success().then_some(()).ok_or_else(|| {
        eyre!(
            "Command failed with status: {:#?} and stderr: {:#?}.",
            out.status,
            String::from_utf8(out.stderr),
        )
        .note("This can happen for many reasons.")
        .suggestion("Read Cargo's output.")
    })?;

    let out_str = String::from_utf8(out.stdout)
        .wrap_err("Failed to decode the standard output.")
        .note("This really should not happen.")
        .suggestion(crate::OPEN_ISSUE_MSG)?;
    log::trace!("Got: {out_str:#?}.");
    Ok(out_str.trim_end().trim_matches('"').to_owned())
}

/// Wrapper around [`home::cargo_home`] with additional reporting context.
pub fn home() -> Result<PathBuf> {
    home::cargo_home()
        .wrap_err("Failed to get the path to Cargo's home.")
        .suggestion("Check the current directory's permissions and your user OS configuration.")
}

/// Fetches the `CARGO` variable from the environment.
fn env_var() -> Result<String> {
    env::var("CARGO")
        .wrap_err("Failed to get the `CARGO` environment variable.")
        .note("This should not happen easily as it is set by Cargo.")
        .suggestion("Run the command through Cargo as intended.")
}

/// Heuristically detects whether the current execution context seems like a
/// testing one or not.
///
/// It currently uses some environment variable that `cargo-test-support`'s
/// `cargo_test` macro sets for invoked Cargo instances. Set
/// `__THIS_IS_REALLY_TESTING_BUT_HUSH` to any value to make this always return
/// `false`. `version_checking` should be `true` when calling this from the
/// `cargo search` version checking.
fn context_seems_testing(version_checking: bool) -> bool {
    (version_checking || env::var_os("__THIS_IS_REALLY_TESTING_BUT_HUSH").is_none())
        && env::var_os("__CARGO_TEST_ROOT").is_some_and(|var| {
            let path = PathBuf::from(var);
            path.is_absolute() && path.is_dir()
        })
}

/// Logs the program and arguments of the given command to DEBUG.
fn log_cmd(cmd: &Command) {
    log::debug!(
        "Running {:#?} with arguments {:#?}...",
        cmd.get_program().to_string_lossy(),
        cmd.get_args()
            .map(OsStr::to_string_lossy)
            .collect::<Vec<_>>(),
    );
}

#[cfg(test)]
mod tests {
    use std::assert_matches;
    use std::sync::{LazyLock, Mutex};

    use cargo_test_macro::cargo_test;

    use super::*;
    use crate::testing;

    const SELF: &str = clap::crate_name!();
    const NONE: &str = "azertyuiop-qsdfghjklm_wxcvbn";
    const RUST_EDITION: u16 = 2024;
    const RUST_VERSION: &str = "1.100.0";
    static LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

    #[cargo_test]
    fn test_singlethreaded_resolve_self_isok() -> Result<()> {
        let _lk = LOCK.lock();
        let _reg = testing::init_registry();
        testing::fake_publish(SELF, "0.0.0");
        testing::set_env();

        assert!(
            resolve_latest_version(
                SELF,
                &DetailedPackageReq {
                    version: "0.0.0".parse()?,
                    ..Default::default()
                },
                RUST_EDITION,
                RUST_VERSION
            )? <= clap::crate_version!().parse()?
        );
        Ok(())
    }

    #[cargo_test]
    fn test_singlethreaded_resolve_none_iserr() -> Result<()> {
        let _lk = LOCK.lock();
        let _reg = testing::init_registry();
        testing::set_env();

        assert!(
            resolve_latest_version(
                NONE,
                &DetailedPackageReq {
                    version: "0.0.0".parse()?,
                    ..Default::default()
                },
                RUST_EDITION,
                RUST_VERSION
            )
            .is_err()
        );
        Ok(())
    }

    #[cargo_test]
    fn test_singlethreaded_resolve_self_unblocked_update() -> Result<()> {
        let _lk = LOCK.lock();
        let _reg = testing::init_registry();
        testing::fake_publish(SELF, "0.1.0");
        testing::fake_publish(SELF, "0.1.1");
        testing::set_env();

        // An update is available and compatible: it should be picked up.
        assert_eq!(
            resolve_latest_version(
                SELF,
                &DetailedPackageReq {
                    version: "0.1.0".parse()?,
                    ..Default::default()
                },
                RUST_EDITION,
                RUST_VERSION
            )?,
            "0.1.1".parse()?,
        );
        Ok(())
    }

    #[cargo_test]
    fn test_singlethreaded_resolve_self_blocked_update() -> Result<()> {
        let _lk = LOCK.lock();
        let _reg = testing::init_registry();
        testing::fake_publish(SELF, "0.1.0");
        testing::fake_publish(SELF, "0.1.1");
        testing::set_env();

        // An update is available, but is blocked: it should be ignored.
        assert_eq!(
            resolve_latest_version(
                SELF,
                &DetailedPackageReq {
                    version: "=0.1.0".parse()?,
                    ..Default::default()
                },
                RUST_EDITION,
                RUST_VERSION
            )?,
            "0.1.0".parse()?,
        );
        Ok(())
    }

    #[cargo_test]
    fn test_singlethreaded_resolve_self_incompatible_update() -> Result<()> {
        let _lk = LOCK.lock();
        let _reg = testing::init_registry();
        testing::fake_publish(SELF, "0.1.0");
        testing::fake_publish(SELF, "0.2.0");
        testing::set_env();

        // An update is available, but is incompatible: it should be ignored.
        assert_eq!(
            resolve_latest_version(
                SELF,
                &DetailedPackageReq {
                    version: "0.1.0".parse()?,
                    ..Default::default()
                },
                RUST_EDITION,
                RUST_VERSION
            )?,
            "0.1.0".parse()?,
        );
        Ok(())
    }

    #[cargo_test]
    fn test_singlethreaded_resolve_self_partially_compatible_update() -> Result<()> {
        let _lk = LOCK.lock();
        let _reg = testing::init_registry();
        testing::fake_publish(SELF, "0.1.0");
        testing::fake_publish(SELF, "0.1.1");
        testing::fake_publish(SELF, "0.2.0");
        testing::set_env();

        // Two updates are available, but only one is compatible: only that one
        // should be picked up and the other should be ignored.
        assert_eq!(
            resolve_latest_version(
                SELF,
                &DetailedPackageReq {
                    version: "0.1.0".parse()?,
                    ..Default::default()
                },
                RUST_EDITION,
                RUST_VERSION
            )?,
            "0.1.1".parse()?,
        );
        Ok(())
    }

    #[cargo_test]
    fn test_singlethreaded_resolvemany_selfandothers_isok() -> Result<()> {
        let _lk = LOCK.lock();
        let _reg = testing::init_registry();
        testing::fake_publish_all([
            (SELF, clap::crate_version!()),
            ("cargo-expand", "1.0.79"),
            ("cargo-tarpaulin", "0.27.3"),
            ("bat", "0.24.0"),
        ]);
        testing::set_env();

        for (pkg, ver) in resolve_latest_versions(&[
            (
                SELF,
                &DetailedPackageReq {
                    version: clap::crate_version!().parse()?,
                    ..Default::default()
                },
            ),
            (
                "cargo-expand",
                &DetailedPackageReq {
                    version: "1.0.79".parse()?,
                    ..Default::default()
                },
            ),
            (
                "cargo-tarpaulin",
                &DetailedPackageReq {
                    version: "0.27.3".parse()?,
                    ..Default::default()
                },
            ),
            (
                "bat",
                &DetailedPackageReq {
                    version: "0.24.0".parse()?,
                    ..Default::default()
                },
            ),
        ])? {
            assert_eq!(
                ver,
                match &*pkg {
                    SELF => clap::crate_version!(),
                    "cargo-expand" => "1.0.79",
                    "cargo-tarpaulin" => "0.27.3",
                    "bat" => "0.24.0",
                    pkg => eyre::bail!("Unexpected package: {pkg:?}"),
                }
                .parse()?,
            );
        }
        Ok(())
    }

    #[cargo_test]
    fn test_singlethreaded_resolvemany_none_iserr() {
        let _lk = LOCK.lock();
        let _reg = testing::init_registry();
        testing::set_env();

        assert!(
            resolve_latest_versions(&[(
                NONE,
                &DetailedPackageReq {
                    version: "0.0.0".parse().unwrap(),
                    ..Default::default()
                }
            )])
            .is_err()
        );
    }

    #[cargo_test(public_network_test)]
    fn test_singlethreaded_binstall() {
        let _lk = LOCK.lock();
        let _reg = testing::init_registry();
        testing::fake_install_all([
            (SELF, clap::crate_version!(), false),
            ("bat", "0.23.0", false),
        ]);
        testing::fake_publish_all([(SELF, clap::crate_version!()), ("bat", "0.24.0")]);
        testing::set_env();

        binstall(
            "bat",
            &DetailedPackageReq {
                version: "0.24.0".parse().unwrap(),
                ..Default::default()
            },
            false,
            false,
            None,
            0,
        )
        .unwrap();
    }

    #[cargo_test]
    fn test_singlethreaded_binstallisavailable_yes() {
        let _lk = LOCK.lock();
        testing::fake_install("cargo-binstall", "0.0.0", false);
        testing::set_env();

        assert!(binstall_is_available(
            &["cargo-binstall".to_owned()].into_iter().collect()
        ));
    }

    #[cargo_test(requires = "cargo-binstall")]
    fn test_singlethreaded_binstallisavailable_emptyset_yes() {
        let _lk = LOCK.lock();
        testing::fake_install("cargo-binstall", "0.0.0", false);
        testing::set_env();

        assert!(binstall_is_available(&BTreeSet::new()));
    }

    #[cargo_test]
    fn test_singlethreaded_binstallisavailable_no() {
        let _lk = LOCK.lock();
        testing::fake_install("abc", "0.0.0", false);
        testing::set_env();

        assert!(!binstall_is_available(
            &["abc".to_owned()].into_iter().collect()
        ));
    }

    // HACK: this effectively disables it all the time unless the tool is
    // temporarily renamed as such.
    #[cargo_test(
        requires = "cargo-binstall.bak",
        ignore_windows = "The previous attribute is not respected there for some reason?"
    )]
    fn test_singlethreaded_binstallisavailable_emptyset_no() {
        let _lk = LOCK.lock();
        testing::fake_install("abc", "0.0.0", false);
        testing::set_env();

        assert!(!binstall_is_available(&BTreeSet::new()));
    }

    // To synchronize with the version installed in CI.
    #[cargo_test(requires = "cargo-binstall")]
    fn test_singlethreaded_binstallversion() {
        let _lk = LOCK.lock();
        testing::fake_install("cargo-binstall", "1.20.1", false);
        testing::set_env();

        assert_eq!(binstall_version().unwrap(), "1.20.1".parse().unwrap());
    }

    #[test]
    fn test_configget_withenv_installroot() -> Result<()> {
        let _lk = LOCK.lock();
        // SAFETY: mutually-exclusive test execution.
        unsafe { env::set_var("CARGO_INSTALL_ROOT", "/tmp") };
        assert_eq!(config_get("install.root")?, "/tmp");
        // SAFETY: mutually-exclusive test execution.
        unsafe { env::remove_var("CARGO_INSTALL_ROOT") };
        Ok(())
    }

    #[test]
    fn test_latest_rust_edition() {
        assert_matches!(latest_rust_edition().unwrap(), 2015 | 2018 | 2021 | 2024);
    }

    #[test]
    fn test_current_rust_version() {
        let rust_version = current_rust_version().unwrap().parse::<Version>().unwrap();
        dbg!(&rust_version);
        assert_eq!(rust_version.major, 1);
        assert_ne!(rust_version.minor, 0);
        assert!(rust_version.patch <= 5);
    }

    #[test]
    fn test_temporary_crate_manifest_minimal() {
        assert_eq!(
            &temporary_crate_manifest(
                "abc",
                &DetailedPackageReq {
                    version: "0.1.0".parse().unwrap(),
                    ..Default::default()
                },
                RUST_EDITION,
                RUST_VERSION
            ),
            "
            [package]
            name = '__tmp__'
            edition = '2024'
            rust-version = '1.100.0'
            [lib]
            path = ''
            [dependencies.'abc']
            version = '^0.1.0'
            default-features = true
            features = []
            \n            \
            \n            \
            \n            \
            \n            \
            \n            \
            \n        \
            ",
        );
    }

    #[test]
    fn test_temporary_crate_manifest_norustversion() {
        assert_eq!(
            &temporary_crate_manifest(
                "abc",
                &DetailedPackageReq {
                    version: "0.1.0".parse().unwrap(),
                    ignore_rust_version: true,
                    ..Default::default()
                },
                RUST_EDITION,
                RUST_VERSION
            ),
            "
            [package]
            name = '__tmp__'
            edition = '2024'
            \n            \
            [lib]
            path = ''
            [dependencies.'abc']
            version = '^0.1.0'
            default-features = true
            features = []
            \n            \
            \n            \
            \n            \
            \n            \
            \n            \
            \n        \
            ",
        );
    }

    #[test]
    fn test_temporary_crate_manifest_nodefaultfeatures() {
        assert_eq!(
            &temporary_crate_manifest(
                "abc",
                &DetailedPackageReq {
                    version: "0.1.0".parse().unwrap(),
                    default_features: false,
                    ..Default::default()
                },
                RUST_EDITION,
                RUST_VERSION
            ),
            "
            [package]
            name = '__tmp__'
            edition = '2024'
            rust-version = '1.100.0'
            [lib]
            path = ''
            [dependencies.'abc']
            version = '^0.1.0'
            default-features = false
            features = []
            \n            \
            \n            \
            \n            \
            \n            \
            \n            \
            \n        \
            ",
        );
    }

    #[test]
    fn test_temporary_crate_manifest_features() {
        assert_eq!(
            &temporary_crate_manifest(
                "abc",
                &DetailedPackageReq {
                    version: "0.1.0".parse().unwrap(),
                    features: vec!["x".to_owned(), "y".to_owned(), "z".to_owned()],
                    ..Default::default()
                },
                RUST_EDITION,
                RUST_VERSION
            ),
            "
            [package]
            name = '__tmp__'
            edition = '2024'
            rust-version = '1.100.0'
            [lib]
            path = ''
            [dependencies.'abc']
            version = '^0.1.0'
            default-features = true
            features = [\"x\", \"y\", \"z\"]
            \n            \
            \n            \
            \n            \
            \n            \
            \n            \
            \n        \
            ",
        );
    }

    #[test]
    fn test_temporary_crate_manifest_registry() {
        assert_eq!(
            &temporary_crate_manifest(
                "abc",
                &DetailedPackageReq {
                    version: "0.1.0".parse().unwrap(),
                    registry: Some("hello".to_owned()),
                    ..Default::default()
                },
                RUST_EDITION,
                RUST_VERSION
            ),
            "
            [package]
            name = '__tmp__'
            edition = '2024'
            rust-version = '1.100.0'
            [lib]
            path = ''
            [dependencies.'abc']
            version = '^0.1.0'
            default-features = true
            features = []
            registry = 'hello'
            \n            \
            \n            \
            \n            \
            \n            \
            \n        \
            ",
        );
    }

    #[test]
    fn test_temporary_crate_manifest_path() {
        assert_eq!(
            &temporary_crate_manifest(
                "abc",
                &DetailedPackageReq {
                    version: "0.1.0".parse().unwrap(),
                    path: Some("hello".to_owned()),
                    ..Default::default()
                },
                RUST_EDITION,
                RUST_VERSION
            ),
            "
            [package]
            name = '__tmp__'
            edition = '2024'
            rust-version = '1.100.0'
            [lib]
            path = ''
            [dependencies.'abc']
            version = '^0.1.0'
            default-features = true
            features = []
            \n            \
            path = 'hello'
            \n            \
            \n            \
            \n            \
            \n        \
            ",
        );
    }

    #[test]
    fn test_temporary_crate_manifest_git() {
        assert_eq!(
            &temporary_crate_manifest(
                "abc",
                &DetailedPackageReq {
                    version: "0.1.0".parse().unwrap(),
                    git: Some("hello".to_owned()),
                    ..Default::default()
                },
                RUST_EDITION,
                RUST_VERSION
            ),
            "
            [package]
            name = '__tmp__'
            edition = '2024'
            rust-version = '1.100.0'
            [lib]
            path = ''
            [dependencies.'abc']
            version = '^0.1.0'
            default-features = true
            features = []
            \n            \
            \n            \
            git = 'hello'
            \n            \
            \n            \
            \n        \
            ",
        );
    }

    #[test]
    fn test_temporary_crate_manifest_branch() {
        assert_eq!(
            &temporary_crate_manifest(
                "abc",
                &DetailedPackageReq {
                    version: "0.1.0".parse().unwrap(),
                    branch: Some("hello".to_owned()),
                    ..Default::default()
                },
                RUST_EDITION,
                RUST_VERSION
            ),
            "
            [package]
            name = '__tmp__'
            edition = '2024'
            rust-version = '1.100.0'
            [lib]
            path = ''
            [dependencies.'abc']
            version = '^0.1.0'
            default-features = true
            features = []
            \n            \
            \n            \
            \n            \
            branch = 'hello'
            \n            \
            \n        \
            ",
        );
    }

    #[test]
    fn test_temporary_crate_manifest_tag() {
        assert_eq!(
            &temporary_crate_manifest(
                "abc",
                &DetailedPackageReq {
                    version: "0.1.0".parse().unwrap(),
                    tag: Some("hello".to_owned()),
                    ..Default::default()
                },
                RUST_EDITION,
                RUST_VERSION
            ),
            "
            [package]
            name = '__tmp__'
            edition = '2024'
            rust-version = '1.100.0'
            [lib]
            path = ''
            [dependencies.'abc']
            version = '^0.1.0'
            default-features = true
            features = []
            \n            \
            \n            \
            \n            \
            \n            \
            tag = 'hello'
            \n        \
            ",
        );
    }

    #[test]
    fn test_temporary_crate_manifest_rev() {
        assert_eq!(
            &temporary_crate_manifest(
                "abc",
                &DetailedPackageReq {
                    version: "0.1.0".parse().unwrap(),
                    rev: Some("hello".to_owned()),
                    ..Default::default()
                },
                RUST_EDITION,
                RUST_VERSION
            ),
            "
            [package]
            name = '__tmp__'
            edition = '2024'
            rust-version = '1.100.0'
            [lib]
            path = ''
            [dependencies.'abc']
            version = '^0.1.0'
            default-features = true
            features = []
            \n            \
            \n            \
            \n            \
            \n            \
            \n            \
            rev = 'hello'\
            \n        \
            ",
        );
    }
}
