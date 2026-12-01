// SPDX-License-Identifier: Apache-2.0 OR MIT

// Refs:
// - https://doc.rust-lang.org/nightly/cargo/commands/cargo-clean.html
// - https://github.com/rust-lang/cargo/blob/0.62.0/src/cargo/ops/cargo_clean.rs

use std::{
    cell::OnceCell,
    collections::{HashMap, HashSet},
    io::Read as _,
    path::{Path, PathBuf},
};

use anyhow::Result;
use camino::{Utf8Path, Utf8PathBuf};
use walkdir::WalkDir;

use crate::{
    cargo::{self, Workspace},
    cli::{self, Args, CleanOptions, UnresolvedArgs},
    context::Context,
    fs,
    metadata::PackageId,
    regex_vec::{RegexVec, RegexVecBuilder},
    term,
};

pub(crate) fn run((mut args, unresolved_args): (Args, UnresolvedArgs)) -> Result<()> {
    let mut ws = Workspace::new(unresolved_args.manifest_path.as_deref(), None, false)?;
    cli::merge_config_and_args(&mut ws, &mut None, &mut args.verbose, unresolved_args.color)?;
    drop(unresolved_args);
    term::set_coloring(&mut ws.config.term.color);

    if !args.workspace && !args.clean.profraw_only {
        for dir in &[&ws.target_dir, &ws.default_output_dir] {
            rm_rf(dir, args.verbose != 0)?;
        }
        if let Some(dir) = &ws.build_dir {
            rm_rf(dir, args.verbose != 0)?;
        }
        return Ok(());
    }

    clean_ws(&ws, &ws.metadata.workspace_members, &args.clean, args.verbose)?;

    Ok(())
}

// TODO: remove need for this.
// If --no-clean, --no-run, or --no-report is used: do not remove artifacts
// Otherwise, remove the followings to avoid false positives/false negatives:
// - build artifacts of crates to be measured for coverage
// - profdata
// - profraw
// - doctest bins
// - old reports
pub(crate) fn clean_partial(cx: &Context) -> Result<()> {
    if cx.args.clean.no_clean {
        return Ok(());
    }

    clean_ws_inner(&cx.ws, &cx.workspace_members.included, cx.args.verbose > 1, false)?;

    let mut cmd = cx.cargo();
    cmd.arg("clean");
    for &id in &cx.workspace_members.included {
        cmd.arg("--package").arg(&*cx.ws.metadata[id].name);
    }
    for dep in &cx.args.dep_coverage {
        cmd.arg("--package").arg(dep);
    }
    cargo::clean_args(cx, &mut cmd);
    if let Err(e) = if cx.args.verbose > 1 { cmd.run() } else { cmd.run_with_output() } {
        warn!("{e:#}");
        return Ok(());
    }

    let (archived, _) = crate::report::archived_workspace_objects(&cx.ws);
    let roots =
        [Some(&cx.ws.target_dir), cx.ws.build_dir.as_ref().filter(|d| *d != &cx.ws.target_dir)];
    for root in roots.into_iter().flatten() {
        for target in std::iter::once("").chain(cx.target_dir_name()) {
            let dir = root.join(target).join(cx.profile_dir_name());
            clean_other_layout(
                &cx.ws,
                &dir,
                &cx.args.dep_coverage,
                &archived,
                cx.args.verbose > 1,
            )?;
        }
    }

    Ok(())
}

fn clean_ws(
    ws: &Workspace,
    pkg_ids: &[PackageId],
    options: &CleanOptions,
    verbose: u8,
) -> Result<()> {
    clean_ws_inner(ws, pkg_ids, verbose != 0, options.profraw_only)?;

    if options.profraw_only {
        return Ok(());
    }

    let mut clean = ws.cargo(verbose);
    clean.args(["clean", "--target-dir", ws.target_dir.as_str()]);
    for &id in pkg_ids {
        clean.arg("--package").arg(&*ws.metadata[id].name);
    }
    if let Some(build_dir) = &ws.build_dir {
        clean.env("CARGO_BUILD_BUILD_DIR", build_dir.as_str());
    }
    if verbose > 0 {
        clean.arg(format!("-{}", "v".repeat(verbose as usize)));
    }
    options.cargo_args(&mut clean);
    clean.dir(&ws.metadata.workspace_root);

    let roots = [Some(&ws.target_dir), ws.build_dir.as_ref().filter(|dir| *dir != &ws.target_dir)];
    let target_list = ws.rustc_print("target-list")?;
    let mut targets: HashMap<_, _> = target_list.lines().map(|t| (t, Path::new(t))).collect();
    let configured = &ws.target_for_config;
    targets.insert(
        configured.triple(),
        configured.spec_path().unwrap_or_else(|| Path::new(configured.triple())),
    );
    targets.insert("", Path::new("")); // host profile

    let (archived, bases) = crate::report::archived_workspace_objects(ws);
    let mut profiles = std::collections::BTreeSet::new();
    for root in roots.into_iter().flatten() {
        for entry in WalkDir::new(root).min_depth(1).max_depth(2).into_iter().flatten() {
            if !entry.file_type().is_dir() {
                continue;
            }
            let Some(path) = Utf8Path::from_path(entry.path()) else { continue };
            let parent = path.parent().unwrap();
            let target = parent.strip_prefix(root).unwrap().as_str();
            let known_target = targets.contains_key(target);
            let profile = path.file_name().unwrap();
            if (known_target || parent.join("CACHEDIR.TAG").is_file())
                && ((known_target && matches!(profile, "debug" | "release"))
                    || path.join(".cargo-lock").is_file()
                    || path.join(".cargo-build-lock").is_file())
            {
                profiles.insert((target.to_owned(), profile.to_owned()));
            } else if root == &ws.target_dir
                && bases.iter().any(|base| path.strip_prefix(root).unwrap() == Utf8Path::new(base))
                && archived.iter().any(|object| object.starts_with(path))
            {
                // Extracted archives have no Cargo lock files. Only walk real profile dirs
                // with recorded workspace binaries; archive paths never go to cargo clean.
                clean_other_layout(ws, path, &[], &archived, verbose != 0)?;
            }
        }
    }
    for (target, profile) in profiles {
        // The other root can contain a symlink at the same relative path.
        if roots.into_iter().flatten().any(|root| {
            let dir = root.as_std_path().join(&target);
            dir.is_symlink() || dir.join(&profile).is_symlink()
        }) {
            continue;
        }
        // For an unconfigured custom target, Cargo no longer has the JSON spec.
        if let Some(target_arg) = targets.get(target.as_str()) {
            let mut cmd = clean.clone();
            if !target.is_empty() {
                cmd.arg("--target").arg(*target_arg);
            }
            if profile != "debug" {
                cmd.args(["--profile", &profile]);
                if profile != "release" {
                    // Cargo clean needs the directory name, even if the manifest no longer
                    // defines the custom profile that created it.
                    let name = profile.replace('-', "_").to_uppercase();
                    cmd.env(format!("CARGO_PROFILE_{name}_INHERITS"), "dev");
                }
            }
            if let Err(e) = if verbose > 0 { cmd.run() } else { cmd.run_with_output() } {
                warn!("{e:#}");
                continue;
            }
        }
        for root in roots.into_iter().flatten() {
            let dir = root.join(&target).join(&profile);
            clean_other_layout(ws, &dir, &[], &archived, verbose != 0)?;
        }
    }
    Ok(())
}

// `cargo clean` only removes artifacts in the build-dir layout of the Cargo that runs it, and the
// v2 layout is the default since Cargo 1.100. Remove the artifacts of the given packages that a
// Cargo with the other layout left in `profile_dir`, otherwise they are reported as object files:
// - v1 layout: `deps/`, `examples/`, and build scripts in `build/<package>-<hash>/`
// - v2 layout: `build/<package>/<hash>/`
// https://github.com/taiki-e/cargo-llvm-cov/issues/536
fn clean_other_layout(
    ws: &Workspace,
    profile_dir: &Utf8Path,
    dependencies: &[String],
    archived: &std::collections::BTreeSet<PathBuf>,
    verbose: bool,
) -> Result<()> {
    if profile_dir.as_std_path().is_symlink()
        || profile_dir.parent().is_some_and(|p| p.as_std_path().is_symlink())
    {
        return Ok(());
    }
    let units = CargoUnits::new(ws, profile_dir, dependencies);
    if !archived.is_empty() {
        units.remove_objects(profile_dir.as_std_path(), verbose, |p, _| {
            archived.contains(p) && !p.with_extension("d").is_file()
        })?;
    }
    for dir in [profile_dir.join("deps"), profile_dir.join("examples")] {
        units.remove_objects(dir.as_std_path(), verbose, |path, stem| {
            units.v1_owner(path, stem, dir.ends_with("examples")).unwrap_or_else(|| {
                archived.contains(path)
                    && (split_cargo_hash(stem).is_some() || !path.with_extension("d").is_file())
            })
        })?;
    }

    let build = profile_dir.join("build");
    if build.as_std_path().is_symlink() {
        return Ok(());
    }
    let Ok(entries) = fs::read_dir(&build) else { return Ok(()) };
    for entry in entries.flatten() {
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let dir = entry.path();
        if units.targets.contains_key(name) {
            // V2 compiled units. A build script execution unit's out is user-generated
            // content. Only rustc invocations produce a dep-* fingerprint.
            for unit in fs::read_dir(&dir)?.flatten() {
                if !unit.file_type()?.is_dir()
                    || !unit.file_name().to_str().is_some_and(is_cargo_hash)
                {
                    continue;
                }
                let unit = unit.path();
                if !unit.join("run").exists() {
                    let compiled = fs::has_compiler_dep_info(&unit);
                    if compiled || !archived.is_empty() {
                        units.remove_objects(&unit.join("out"), verbose, |path, stem| {
                            (compiled && units.owns_target(name, unit_target(stem, &unit), path))
                                || archived.contains(path)
                        })?;
                    }
                }
            }
        }
        if let Some((pkg, hash)) = split_cargo_hash(name) {
            if !units.fingerprints.contains_key(hash) {
                continue;
            }
            // V1 compilation and execution share build/<package>-<hash>. Leave the
            // execution unit's out directory and all its contents to the build script.
            units.remove_objects(&dir, verbose, |path, stem| {
                (stem.starts_with("build-script-") || stem.starts_with("build_script_"))
                    && units.owns_target(pkg, split_cargo_hash(stem).map_or(stem, |(s, _)| s), path)
            })?;
        }
    }
    Ok(())
}

fn is_cargo_hash(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn split_cargo_hash(name: &str) -> Option<(&str, &str)> {
    let (name, hash) = name.rsplit_once('-')?;
    is_cargo_hash(hash).then_some((name, hash))
}

// In v2 an unhashed target name may itself end in a 16-digit hex string.
fn unit_target<'a>(stem: &'a str, unit: &Path) -> &'a str {
    split_cargo_hash(stem)
        .filter(|(_, hash)| unit.file_name().is_some_and(|h| h == *hash))
        .map_or(stem, |(target, _)| target)
}

pub(crate) struct CargoUnits<'a> {
    // An explicitly requested dependency can declare targets that cargo metadata --no-deps omits.
    targets: HashMap<&'a str, Option<HashSet<String>>>,
    fingerprints: HashMap<String, (PathBuf, Option<&'a str>)>,
    unhashed: OnceCell<HashMap<(bool, String), Option<bool>>>,
    artifact_profile: Utf8PathBuf,
    // The final artifact may be a hard link or a copy of a primary build output.
    copies: OnceCell<HashMap<String, Vec<PathBuf>>>,
}

impl<'a> CargoUnits<'a> {
    pub(crate) fn new(ws: &'a Workspace, profile: &Utf8Path, dependencies: &'a [String]) -> Self {
        let mut targets = HashMap::new();
        for &id in &ws.metadata.workspace_members {
            let pkg = &ws.metadata[id];
            let names = pkg.targets.iter().map(|t| t.name.replace('-', "_")).collect();
            targets.insert(&*pkg.name, Some(names));
        }
        for dep in dependencies {
            targets.entry(dep.as_str()).or_insert(None);
        }
        let mut fingerprints = HashMap::new();
        if let Ok(entries) = fs::read_dir(profile.join(".fingerprint")) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if let Some((pkg, hash)) = name.to_str().and_then(split_cargo_hash) {
                    let package = targets.get_key_value(pkg).map(|(&pkg, _)| pkg);
                    fingerprints.insert(hash.to_owned(), (entry.path(), package));
                }
            }
        }
        let artifact_profile = ws
            .build_dir
            .as_ref()
            .and_then(|build| profile.strip_prefix(build).ok())
            .map_or_else(|| profile.to_owned(), |p| ws.target_dir.join(p));
        Self {
            targets,
            fingerprints,
            unhashed: OnceCell::new(),
            artifact_profile,
            copies: OnceCell::new(),
        }
    }

    fn owns_target(&self, package: &str, stem: &str, path: &Path) -> bool {
        let Some(targets) = self.targets.get(package) else { return false };
        targets.as_ref().is_none_or(|targets| {
            let name = stem.replace('-', "_");
            targets.contains(&name)
                || (path.extension().is_some_and(|e| !e.eq_ignore_ascii_case("exe"))
                    && name.strip_prefix("lib").is_some_and(|n| targets.contains(n)))
        })
    }

    fn v1_owner(&self, path: &Path, stem: &str, example: bool) -> Option<bool> {
        if let Some((name, hash)) = split_cargo_hash(stem) {
            let (_, pkg) = self.fingerprints.get(hash)?;
            return Some(pkg.is_some_and(|pkg| self.owns_target(pkg, name, path)));
        }
        // Some v1 example, library and MSVC outputs are unhashed. Their compilation
        // fingerprints (not their test harnesses) identify the target and output directory.
        self.unhashed
            .get_or_init(|| {
                let mut names = HashMap::new();
                for (dir, pkg) in self.fingerprints.values() {
                    let Ok(entries) = fs::read_dir(dir) else { continue };
                    for entry in entries.flatten() {
                        let name = entry.file_name();
                        let Some((kind, target)) = name
                            .to_str()
                            .and_then(|n| n.strip_prefix("dep-"))
                            .and_then(|n| n.split_once('-'))
                        else {
                            continue;
                        };
                        if !matches!(kind, "lib" | "example" | "bin") {
                            continue;
                        }
                        let name = target.replace('-', "_");
                        let ours = pkg.is_some_and(|pkg| {
                            self.targets[pkg].as_ref().is_none_or(|targets| targets.contains(&name))
                        });
                        let mut record = |name| {
                            let owner =
                                names.entry((kind == "example", name)).or_insert(Some(ours));
                            if *owner != Some(ours) {
                                *owner = None;
                            }
                        };
                        if kind != "bin" {
                            record(format!("lib{name}"));
                        }
                        record(name);
                    }
                }
                names
            })
            .get(&(example, stem.replace('-', "_")))
            .copied()
            .flatten()
    }

    /// Classify regular Cargo unit outputs, leaving files without Cargo metadata to the
    /// caller's fallback. A selected dependency need not use its package name as its crate name.
    pub(crate) fn object_owner(&self, profile: &Utf8Path, path: &Path) -> Option<bool> {
        let dir = path.parent()?;
        let stem = fs::file_stem_recursive(path)?.to_str()?;
        if dir.parent() == Some(profile.as_std_path()) {
            return match dir.file_name()?.to_str()? {
                "deps" => self.v1_owner(path, stem, false),
                "examples" => self.v1_owner(path, stem, true),
                _ => None,
            };
        }
        let unit = dir.parent()?;
        let pkg = unit.parent()?;
        let build = pkg.parent()?;
        if dir.ends_with("out")
            && build.ends_with("build")
            && build.parent() == Some(profile.as_std_path())
        {
            return Some(self.owns_target(
                pkg.file_name()?.to_str()?,
                unit_target(stem, unit),
                path,
            ));
        }
        None
    }

    pub(crate) fn matching<'b>(&'b self, primary: &'b Path) -> impl Iterator<Item = &'b Path> {
        let copies = self.copies.get_or_init(|| {
            let mut copies = HashMap::<_, Vec<_>>::new();
            let examples = self.artifact_profile.join("examples");
            for dir in [&*self.artifact_profile, &examples] {
                if dir.as_std_path().is_symlink()
                    || dir.parent().is_some_and(|p| p.as_std_path().is_symlink())
                {
                    continue;
                }
                let Ok(entries) = fs::read_dir(dir) else { continue };
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.with_extension("d").is_file() && is_possible_object(&path) {
                        if let Some(stem) = fs::file_stem_recursive(&path).and_then(|s| s.to_str())
                        {
                            copies.entry(stem.replace('-', "_")).or_default().push(path);
                        }
                    }
                }
            }
            copies
        });
        let stem = fs::file_stem_recursive(primary).and_then(|s| s.to_str()).unwrap_or_default();
        let name = match primary.parent() {
            Some(out) if out.ends_with("out") => {
                out.parent().map_or(stem, |unit| unit_target(stem, unit))
            }
            _ => split_cargo_hash(stem).map_or(stem, |(name, _)| name),
        }
        .replace('-', "_");
        copies.get(&name).into_iter().flatten().map(PathBuf::as_path).filter(move |&copy| {
            copy != primary
                && copy.extension() == primary.extension()
                && same_artifact(primary, copy)
        })
    }

    fn remove_objects(
        &self,
        dir: &Path,
        verbose: bool,
        owns: impl Fn(&Path, &str) -> bool,
    ) -> Result<()> {
        if dir.is_symlink() {
            return Ok(());
        }
        let Ok(entries) = fs::read_dir(dir) else { return Ok(()) };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(stem) = fs::file_stem_recursive(&path).and_then(|s| s.to_str()) else {
                continue;
            };
            if !is_possible_object(&path) || !owns(&path, stem) {
                continue;
            }
            for copy in self.matching(&path) {
                rm_rf(copy, verbose)?;
            }
            rm_rf(path, verbose)?;
        }
        Ok(())
    }
}

fn is_possible_object(path: &Path) -> bool {
    // A workspace clean can encounter host and cross-target artifacts together.
    let windows = path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe") || ext.eq_ignore_ascii_case("dll"));
    if !fs::is_object(path, windows) {
        return false;
    }
    #[cfg(not(unix))]
    if !windows {
        // Without Unix mode bits, recognize ELF, Wasm and Mach-O, including universal binaries.
        let mut magic = [0; 4];
        return fs::open(path).is_ok_and(|mut f| f.read_exact(&mut magic).is_ok())
            && matches!(
                &magic,
                b"\x7fELF"
                    | b"\0asm"
                    | [0xFE, 0xED, 0xFA, 0xCE | 0xCF]
                    | [0xCE | 0xCF, 0xFA, 0xED, 0xFE]
                    | [0xCA, 0xFE, 0xBA, 0xBE | 0xBF]
                    | [0xBE | 0xBF, 0xBA, 0xFE, 0xCA]
            );
    }
    true
}

fn same_artifact(primary: &Path, copy: &Path) -> bool {
    if same_file::is_same_file(primary, copy).unwrap_or(false) {
        return true;
    }
    // Only compare surviving candidates with the same artifact name, extension and size.
    let (Ok(mut primary), Ok(mut copy)) = (fs::open(primary), fs::open(copy)) else { return false };
    let (Ok(primary_meta), Ok(copy_meta)) = (primary.metadata(), copy.metadata()) else {
        return false;
    };
    if primary_meta.len() == 0 || primary_meta.len() != copy_meta.len() {
        return false;
    }
    let (mut original, mut candidate) = ([0; 8192], [0; 8192]);
    while let Ok(count) = primary.read(&mut original) {
        if count == 0 {
            return copy.read(&mut candidate).ok() == Some(0);
        }
        if copy.read_exact(&mut candidate[..count]).is_err()
            || original[..count] != candidate[..count]
        {
            return false;
        }
    }
    false
}

fn clean_ws_inner(
    ws: &Workspace,
    pkg_ids: &[PackageId],
    verbose: bool,
    profraw_only: bool,
) -> Result<()> {
    clean_profraw_files(ws, verbose)?;

    if profraw_only {
        return Ok(());
    }

    for format in &["html", "text"] {
        rm_rf(ws.default_output_dir.join(format), verbose)?;
    }

    rm_rf(&ws.doctests_dir, verbose)?;
    rm_rf(&ws.profdata_file, verbose)?;

    clean_trybuild_artifacts(ws, pkg_ids, verbose)?;
    clean_ui_test_artifacts(ws, verbose)?;
    Ok(())
}

fn clean_profraw_files(ws: &Workspace, verbose: bool) -> Result<()> {
    for path in glob::glob(
        Utf8Path::new(&glob::Pattern::escape(ws.target_dir.as_str())).join("*.profraw").as_str(),
    )?
    .filter_map(Result::ok)
    {
        rm_rf(path, verbose)?;
    }
    Ok(())
}

fn pkg_hash_re(ws: &Workspace, pkg_ids: &[PackageId]) -> RegexVec {
    let mut re = RegexVecBuilder::new("^(lib)?(", ")(-[0-9a-f]{7,})?$");
    for &id in pkg_ids {
        re.or(&ws.metadata[id].name.replace('-', "(-|_)"));
    }
    re.build().unwrap()
}

fn clean_trybuild_artifacts(ws: &Workspace, pkg_ids: &[PackageId], verbose: bool) -> Result<()> {
    let trybuild_target_dir = ws.trybuild_target_dir();
    let re = pkg_hash_re(ws, pkg_ids);

    for e in WalkDir::new(trybuild_target_dir).into_iter().filter_map(Result::ok) {
        let path = e.path();
        if let Some(file_stem) = fs::file_stem_recursive(path).unwrap().to_str() {
            if re.is_match(file_stem) {
                rm_rf(path, verbose)?;
            }
        }
    }
    Ok(())
}

fn clean_ui_test_artifacts(ws: &Workspace, verbose: bool) -> Result<()> {
    let ui_test_target_dir = ws.ui_test_target_dir();
    rm_rf(ui_test_target_dir, verbose)?;
    Ok(())
}

fn rm_rf(path: impl AsRef<Path>, verbose: bool) -> Result<()> {
    let path = path.as_ref();
    // Using std::fs instead of crate::fs is okay here since we ignore error contents
    #[allow(clippy::disallowed_methods)]
    let m = std::fs::symlink_metadata(path);
    if m.as_ref().is_ok_and(fs::Metadata::is_dir) {
        if verbose {
            status!("Removing", "{}", path.display());
        }
        fs::remove_dir_all(path)?;
    } else if m.is_ok() {
        if verbose {
            status!("Removing", "{}", path.display());
        }
        fs::remove_file(path)?;
    }
    Ok(())
}
