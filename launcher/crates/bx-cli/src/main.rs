//! Track A (M1-A1): Native ARM64 macOS CLI for BetterXen hybrid execution.

mod drives;
mod gdk_libs;
mod stage;
mod supervise;

use std::collections::BTreeMap;
use std::env;
use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{Duration, Instant};

use bx_probe::{ShimTrack, classify_dll, probe_pe32_plus};
use bx_telemetry::{ShaderGap, ShaderGapGroup, TraceSummary, TrapCount, summarize_jsonl};
use dxbc_accc::inspect_dxbc;
use supervise::{Outcome, Stop};

// `xaudio2_9` is a Wine built-in module name: without a native override Wine loads its
// own implementation even when the shim sits beside the executable (measured on CrossOver
// 26.3, where test_audio_playback saw Wine's mfplat/mfreadwrite-backed engine instead of ours).
const SHIM_DLL_OVERRIDES: &str = "bx_runtime_veh,d3d12_xs,xg_xs,xmem,xcrdapi,XCRDAPI,xgameruntime,acphal,AcpHal,xapu,chad,gameinput,GameInput,xaudio2_9,\
api-ms-win-core-psm-appnotify-l1-1-0,api-ms-win-core-psm-appnotify-l1-1-1,\
ext-ms-win-rtcore-ntuser-message-l1-1-0,ext-ms-win-rtcore-ntuser-message-ansi-l1-1-0,\
ext-ms-win-rtcore-ntuser-window-l1-1-0,ext-ms-win-rtcore-ntuser-window-ansi-l1-1-0=n,b";

/// Accepted `--backend` values. CrossOver ignores an unknown value silently, so one is refused.
const BACKENDS: [&str; 4] = ["d3dmetal", "dxmt", "dxvk", "wined3d"];

const SAFE_CHILD_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";

const HOST_ENV_ALLOWLIST: &[&str] = &[
    "HOME",
    "USER",
    "LOGNAME",
    "TMPDIR",
    "LANG",
    "LC_ALL",
    "TERM",
    "DISPLAY",
    "XPC_FLAGS",
    "XPC_SERVICE_NAME",
];

/// Opt-in `bx_runtime_veh.dll` diagnostic switches. They carry addresses and counts, never
/// credentials, so the isolated guest environment lets them through by name; every other
/// variable is still stripped.
const DIAGNOSTIC_ENV_ALLOWLIST: &[&str] = &[
    // `runtime_veh` reads BX_LOG_LEVEL once at DLL load, before the guest's
    // main() can call SetEnvironmentVariableA, so it must arrive in the
    // guest's initial environment. BX_CONSOLE_SHADERS gates the opt-in
    // console-shader translation path in d3d12_xs.
    "BX_LOG_LEVEL",
    // test_m5_soak reads its default soak duration before its main loop; the value
    // is a non-negative second count, never a secret.
    "BX_SOAK_SECONDS",
    "BX_CONSOLE_SHADERS",
    // The xcrdapi per-request probe switch (#121). 0/1 only: it gates diagnostic
    // logging, never addressing, so it carries nothing sensitive.
    "BX_DSTORAGE_TRACE",
    "BX_VEH_AV_CONTEXT",
    "BX_VEH_AV_ALL",
    "BX_VEH_WATCH",
    "BX_VEH_WATCH_RANGE",
    "BX_VEH_WATCH_RANGE_MAX",
    "BX_VEH_HIT",
    "BX_VEH_HIT_ALL",
    "BX_VEH_HIT_RDX",
    "BX_VEH_SAMPLE",
];

fn usage_text() -> &'static str {
    "BetterXen Hybrid CLI (bx-cli)\n\
     \n\
     Usage:\n\
       bx-cli doctor                         Inspect Apple Silicon host, Rosetta 2, CrossOver & mingw-w64\n\
       bx-cli probe <pe32+_path>             Classify PE32+ imports by BetterXen track (A-E)\n\
       bx-cli shader <dxbc_blob_path>        Classify a DXBC shader container (DXIL vs ACCC/FSPX)\n\
       bx-cli shader translate <vs> <ps> --out <dir> [--root <layout>]   Translate a console VS/PS pair to HLSL (gfx10-translate); writes vs.hlsl, ps.hlsl and layout.txt. <layout> describes the root signature, e.g. T,S:0:0,C2:1:0,B:2:0[,mem]\n\
       bx-cli shader coverage <dir>          Rank what blocks translation across a folder of *_VS.* / *_PS.* shaders\n\
       bx-cli setup [--find] [--target-exe <path>] [--gdk-root <dir>] [--ghidra-results <dir>] [--dxc-dir <dir>]   Remember where the target build, the GDK, the target build's Ghidra results and open-source DXC are on this machine (saved outside the repository); --find searches the home folder for them\n\
       bx-cli preflight                      Check everything work needs: host, CrossOver, the target build, the GDK, the Ghidra results, disk space. Fails if anything is missing\n\
       bx-cli trace <log.jsonl>              Summarize bx_runtime_veh JSONL diagnostics\n\
       bx-cli run --exe <path> [--shims <dir>] [--bottle <name> | --prefix <dir>] [--profile lockhart|anaconda] [--log <path>] [--inherit-env] [--timeout <secs>] [--backend d3dmetal|dxmt|dxvk|wined3d (needs --bottle)]\n\
       (shims default to build-shims/bin; a timeout or signal stops the whole bottle or prefix)\n"
}

fn run_capture(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).output().ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        None
    }
}

fn cmd_doctor() -> ExitCode {
    let arch = run_capture("uname", &["-m"]).unwrap_or_else(|| "unknown".into());
    let macos = run_capture("sw_vers", &["-productVersion"]).unwrap_or_else(|| "unknown".into());
    let cpu = run_capture("sysctl", &["-n", "machdep.cpu.brand_string"])
        .unwrap_or_else(|| "unknown".into());
    let mem_bytes: u64 = run_capture("sysctl", &["-n", "hw.memsize"])
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let mem_gb = mem_bytes / (1024 * 1024 * 1024);
    let default_profile = if mem_gb >= 32 { "anaconda" } else { "lockhart" };

    let crossover_ver = run_capture(
        "defaults",
        &[
            "read",
            "/Applications/CrossOver.app/Contents/Info.plist",
            "CFBundleShortVersionString",
        ],
    );
    let d3dmetal_exists = Path::new(
        "/Applications/CrossOver.app/Contents/SharedSupport/CrossOver/lib64/apple_gptk/external/D3DMetal.framework",
    )
    .exists();
    let mingw = run_capture("which", &["x86_64-w64-mingw32-g++"]);
    let rosetta = Command::new("pgrep")
        .args(["-q", "oahd"])
        .status()
        .is_ok_and(|s| s.success());

    println!("=== BetterXen Host Doctor ===");
    println!("Host arch        : {arch}");
    println!("CPU              : {cpu}");
    println!("macOS            : {macos}");
    println!("Unified memory   : {mem_gb} GiB (recommended profile: {default_profile})");
    println!(
        "Rosetta 2 (oahd) : {}",
        if rosetta { "active" } else { "not detected" }
    );
    println!(
        "CrossOver        : {}",
        crossover_ver.as_deref().unwrap_or("not installed")
    );
    println!(
        "D3DMetal.fwk     : {}",
        if d3dmetal_exists {
            "present"
        } else {
            "not found"
        }
    );
    println!(
        "mingw-w64 g++    : {}",
        mingw
            .as_deref()
            .unwrap_or("missing (brew install mingw-w64)")
    );
    report_slow_state_causes(mem_bytes);
    ExitCode::SUCCESS
}

/// Report the two host conditions that produce a measured 3-4x slowdown that is not the
/// shim's fault, without changing either one.
///
/// Both come from an independently measured console-on-Apple-Silicon stack (see
/// `docs/research/victory-halfwave-adaptation-audit.md`): macOS evicting wired GPU memory
/// inside the driver's submit call (kernel log `FAILED To Free`), and App Nap throttling a
/// covered window. Neither is diagnosable from inside a guest process, so `doctor` reports
/// the host setting and the exact log predicate to check afterwards.
fn report_slow_state_causes(mem_bytes: u64) {
    let wire_limit: u64 = run_capture("sysctl", &["-n", "vm.global_user_wire_limit"])
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    println!();
    println!("=== Slow-run causes (read-only; nothing is changed) ===");
    if wire_limit > 0 {
        println!(
            "vm.global_user_wire_limit : {} GiB{}",
            wire_limit / (1024 * 1024 * 1024),
            if mem_bytes > 0 && wire_limit == mem_bytes {
                " (= all physical memory)"
            } else {
                ""
            }
        );
    } else {
        println!("vm.global_user_wire_limit : not reported by this kernel");
    }
    let app_nap = run_capture("defaults", &["read", "-g", "NSAppSleepDisabled"])
        .map(|v| v.trim().to_string())
        .unwrap_or_else(|| "unset".into());
    println!("NSAppSleepDisabled        : {app_nap} (unset means App Nap is on)");
    println!("After a run that got slow, tell the two causes apart with:");
    println!(
        "  /usr/bin/log show --last 30m --predicate \'process == \"kernel\" AND eventMessage \
         CONTAINS \"FAILED To Free\"\' | grep -c \"FAILED To Free\""
    );
    println!(
        "  /usr/bin/log show --last 30m --predicate \'process == \"runningboardd\" AND \
         eventMessage CONTAINS \"Set AppNap state\"\' | grep -c \"cpu:Y\""
    );
    println!("A non-zero first count means the GPU driver evicted the title\'s wired memory;");
    println!("a non-zero second means macOS throttled the window. See");
    println!("docs/testing/slow-runs.md for what each one means and the trade-offs.");
}

/// One preflight requirement: its name and what was found, or why it is not met.
type Requirement = (&'static str, Result<String, String>);

/// A check of one local setting: what was found, or why it is not usable.
type SettingCheck = fn(Option<&str>) -> Result<String, String>;

/// The GDK header BetterXen's Xbox-layout tables are generated from. Finding it under
/// `BX_GDK_ROOT` is the evidence that the GDK is really there. The walk is bounded so a wrong
/// root (a home directory, say) cannot make preflight crawl a disk.
const GDK_MARKER: &str = "d3d12_xs.h";

fn find_gdk_marker(root: &Path) -> Option<PathBuf> {
    const MAX_DEPTH: usize = 8;
    const MAX_ENTRIES: usize = 200_000;
    let mut seen = 0usize;
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            seen += 1;
            if seen > MAX_ENTRIES {
                return None;
            }
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_file() && entry.file_name() == GDK_MARKER {
                return Some(path);
            }
            if kind.is_dir() && depth < MAX_DEPTH {
                stack.push((path, depth + 1));
            }
        }
    }
    None
}

/// Where this machine's local settings live: outside every checkout, so they cannot be
/// committed, and shared by every worktree, shell and agent session of this user.
fn local_config_path() -> Option<PathBuf> {
    let base = env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
    Some(base.join("betterxen").join("local.conf"))
}

/// `key = value` lines; `#` starts a comment. Unknown keys are kept by [`write_local_config`].
fn parse_local_config(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            let (key, value) = line.split_once('=')?;
            Some((key.trim().to_owned(), value.trim().to_owned()))
        })
        .collect()
}

fn read_local_config(path: &Path) -> BTreeMap<String, String> {
    fs::read_to_string(path)
        .map(|text| parse_local_config(&text))
        .unwrap_or_default()
}

fn write_local_config(path: &Path, values: &BTreeMap<String, String>) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut text = String::from(
        "# BetterXen local settings for this machine (written by `bx-cli setup`).\n\
         # Never commit this file or its contents.\n",
    );
    for (key, value) in values {
        let _ = writeln!(text, "{key} = {value}");
    }
    fs::write(path, text)
}

/// A local setting: the environment variable wins (a one-off override), then the saved file.
fn local_setting(env_name: &str, key: &str, config: &BTreeMap<String, String>) -> Option<String> {
    env::var(env_name)
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| config.get(key).cloned())
}

const TARGET_EXE_KEY: &str = "target_exe";
const GDK_ROOT_KEY: &str = "gdk_root";
const GHIDRA_RESULTS_KEY: &str = "ghidra_results";
const DXC_DIR_KEY: &str = "dxc_dir";

/// The static-analysis results of the target build, recognised by structure: a folder with the
/// run's `RUN_REPORT.md`, a `decompiled/` folder, and `exports/<program>/` folders each holding a
/// `manifest.json` (naming the program) and a `functions.csv`.
const GHIDRA_REPORT: &str = "RUN_REPORT.md";

/// The `"program"` value of an exports manifest, read without a JSON parser.
fn manifest_program(text: &str) -> Option<String> {
    let rest = &text[text.find("\"program\"")? + "\"program\"".len()..];
    let rest = rest
        .trim_start()
        .strip_prefix(':')?
        .trim_start()
        .strip_prefix('"')?;
    Some(rest[..rest.find('"')?].to_owned())
}

/// The programs a Ghidra results folder covers, or `None` when it is not one.
fn ghidra_programs(root: &Path) -> Option<Vec<String>> {
    if !root.join(GHIDRA_REPORT).is_file() || !root.join("decompiled").is_dir() {
        return None;
    }
    let mut programs = Vec::new();
    for entry in fs::read_dir(root.join("exports")).ok()?.flatten() {
        let dir = entry.path();
        if !dir.join("functions.csv").is_file() {
            continue;
        }
        if let Some(program) = fs::read_to_string(dir.join("manifest.json"))
            .ok()
            .and_then(|text| manifest_program(&text))
        {
            programs.push(program);
        }
    }
    (!programs.is_empty()).then_some(programs)
}

/// Whether the results cover the executable at `target` (by its file name, compared on this
/// machine only).
fn ghidra_covers(root: &Path, target: &Path) -> bool {
    let Some(name) = target
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
    else {
        return false;
    };
    ghidra_programs(root)
        .is_some_and(|programs| programs.iter().any(|p| p.to_ascii_lowercase() == name))
}

/// An Xbox Series title's executable is recognised by structure, never by name: a large PE32+
/// file that imports the console's D3D12 library. BetterXen's own test executables import it
/// too, but they are small and live in build folders the search skips.
const TITLE_IMPORT: &str = "d3d12_xs.dll";
const TITLE_MIN_BYTES: u64 = 16 << 20;

fn looks_like_title(path: &Path) -> bool {
    let large = fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() >= TITLE_MIN_BYTES);
    if !large {
        return false;
    }
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    probe_pe32_plus(&bytes).is_ok_and(|pe| {
        pe.imports
            .keys()
            .any(|dll| dll.eq_ignore_ascii_case(TITLE_IMPORT))
    })
}

/// The folder to remember for a GDK header found at `header`: the first folder below a
/// well-known top-level folder of `home` (Documents, Downloads, ...), or below `home` itself.
fn gdk_root_for(home: &Path, header: &Path) -> Option<PathBuf> {
    const TOP_LEVEL: &[&str] = &["Documents", "Downloads", "Desktop", "Developer", "Projects"];
    let relative = header.strip_prefix(home).ok()?;
    let mut parts = relative.components();
    let first = parts.next()?.as_os_str().to_owned();
    let mut root = home.join(&first);
    if TOP_LEVEL.iter().any(|name| first == *name) {
        root = root.join(parts.next()?.as_os_str());
    }
    (root.is_dir() && root != header).then_some(root)
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Found {
    gdk_roots: Vec<PathBuf>,
    target_exes: Vec<PathBuf>,
    ghidra_results: Vec<PathBuf>,
    /// The search gave up before visiting everything.
    truncated: bool,
}

/// Searches `home` for the GDK (by its header) and for Xbox Series executables (by structure).
/// Hidden folders, `Library`, application bundles and build folders are skipped, and the walk is
/// bounded so it always ends.
fn search_for_materials(home: &Path) -> Found {
    const MAX_DEPTH: usize = 14;
    const MAX_ENTRIES: usize = 3_000_000;
    const SKIP: &[&str] = &[
        "Library",
        "node_modules",
        "target",
        "build-shims",
        "Applications",
    ];
    let mut found = Found::default();
    let mut seen = 0usize;
    let mut stack = vec![(home.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            seen += 1;
            if seen > MAX_ENTRIES {
                found.truncated = true;
                return found;
            }
            let name = entry.file_name();
            let name_text = name.to_string_lossy();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() {
                let skip = name_text.starts_with('.')
                    || name_text.ends_with(".app")
                    || name_text.ends_with(".photoslibrary")
                    || SKIP.iter().any(|s| name_text == *s);
                if !skip && depth < MAX_DEPTH {
                    stack.push((path, depth + 1));
                }
            } else if kind.is_file() {
                if name_text == GHIDRA_REPORT {
                    if let Some(dir) = path.parent()
                        && ghidra_programs(dir).is_some()
                    {
                        found.ghidra_results.push(dir.to_path_buf());
                    }
                } else if name_text == GDK_MARKER {
                    if let Some(root) = gdk_root_for(home, &path)
                        && !found.gdk_roots.contains(&root)
                        && check_gdk_root(root.to_str()).is_ok()
                    {
                        found.gdk_roots.push(root);
                    }
                } else if name_text.to_ascii_lowercase().ends_with(".exe")
                    && looks_like_title(&path)
                {
                    found.target_exes.push(path);
                }
            }
        }
    }
    found.gdk_roots.sort();
    found.target_exes.sort();
    found.ghidra_results.sort();
    // The GDK ships tools that import the same library; they are not titles.
    let roots = found.gdk_roots.clone();
    found
        .target_exes
        .retain(|exe| !roots.iter().any(|root| exe.starts_with(root)));
    found.target_exes = distinct_builds(std::mem::take(&mut found.target_exes));
    found
}

fn content_hash(path: &Path) -> Option<(u64, u64)> {
    let bytes = fs::read(path).ok()?;
    // FNV-1a: only to tell copies of one file from different files, never recorded anywhere.
    let hash = bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x100_0000_01b3)
    });
    Some((bytes.len() as u64, hash))
}

/// How many of the DLLs an executable imports are present in its own folder. A title ships some
/// of its DLLs beside it, so the real installation scores higher than a stray copy of the file.
fn companion_dlls(path: &Path) -> usize {
    let Some(dir) = path.parent() else {
        return 0;
    };
    let Ok(bytes) = fs::read(path) else {
        return 0;
    };
    let Ok(pe) = probe_pe32_plus(&bytes) else {
        return 0;
    };
    let present: Vec<String> = fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().to_ascii_lowercase())
                .collect()
        })
        .unwrap_or_default();
    pe.imports
        .keys()
        .filter(|dll| present.contains(&dll.to_ascii_lowercase()))
        .count()
}

/// Byte-identical copies are one build. Of the copies, the one with the most of its imported
/// DLLs beside it is kept: that is the installation, and the others are stray copies of the file.
fn distinct_builds(candidates: Vec<PathBuf>) -> Vec<PathBuf> {
    distinct_builds_by(candidates, companion_dlls)
}

fn distinct_builds_by(candidates: Vec<PathBuf>, siblings: impl Fn(&Path) -> usize) -> Vec<PathBuf> {
    let mut builds: Vec<((u64, u64), PathBuf)> = Vec::new();
    for path in candidates {
        let Some(identity) = content_hash(&path) else {
            continue;
        };
        match builds.iter_mut().find(|(known, _)| *known == identity) {
            Some((_, kept)) => {
                if siblings(&path) > siblings(kept) {
                    *kept = path;
                }
            }
            None => builds.push((identity, path)),
        }
    }
    builds.into_iter().map(|(_, path)| path).collect()
}

/// `bx-cli setup --find`: fills in whichever of the two settings is not already valid. A GDK is
/// a GDK, so the first one found is used. A target build is saved only when exactly one is found:
/// which build to use is the collaborator's choice, not the tool's.
fn find_materials(config: &mut BTreeMap<String, String>) -> bool {
    let need_target = check_target_exe(config.get(TARGET_EXE_KEY).map(String::as_str)).is_err();
    let need_gdk = check_gdk_root(config.get(GDK_ROOT_KEY).map(String::as_str)).is_err();
    let need_ghidra = check_ghidra_for_target(
        config.get(GHIDRA_RESULTS_KEY).map(String::as_str),
        config.get(TARGET_EXE_KEY).map(String::as_str),
    )
    .is_err();
    if !need_target && !need_gdk && !need_ghidra {
        return false;
    }
    let Some(home) = env::var_os("HOME").map(PathBuf::from) else {
        eprintln!("--find: no HOME to search");
        return false;
    };
    println!(
        "Searching the home folder for the GDK, the target build and its Ghidra results (this can take a minute)..."
    );
    let found = search_for_materials(&home);
    let mut changed = false;
    if need_gdk {
        match found.gdk_roots.first() {
            Some(root) => {
                config.insert(GDK_ROOT_KEY.to_owned(), root.to_string_lossy().into_owned());
                changed = true;
                println!("  GDK          : found and saved");
            }
            None => println!("  GDK          : not found in the home folder"),
        }
    }
    if need_target {
        match found.target_exes.as_slice() {
            [only] => {
                config.insert(
                    TARGET_EXE_KEY.to_owned(),
                    only.to_string_lossy().into_owned(),
                );
                changed = true;
                println!("  target build : found and saved");
            }
            [] => println!("  target build : no Xbox Series executable found in the home folder"),
            several => {
                println!(
                    "  target build : {} Xbox Series executables found; choose one with --target-exe:",
                    several.len()
                );
                for path in several {
                    println!("    {}", path.display());
                }
            }
        }
    }
    if need_ghidra {
        // Results are only useful for the build being worked on: the first that covers it.
        let target = config.get(TARGET_EXE_KEY).map(PathBuf::from);
        let covering = target
            .as_deref()
            .and_then(|t| found.ghidra_results.iter().find(|r| ghidra_covers(r, t)));
        match (covering, target.is_some(), found.ghidra_results.is_empty()) {
            (Some(results), _, _) => {
                config.insert(
                    GHIDRA_RESULTS_KEY.to_owned(),
                    results.to_string_lossy().into_owned(),
                );
                changed = true;
                println!("  Ghidra results: found and saved");
            }
            (None, false, _) => {
                println!("  Ghidra results: set the target build first, then run --find again")
            }
            (None, true, true) => println!("  Ghidra results: not found in the home folder"),
            (None, true, false) => {
                println!("  Ghidra results: found, but none covers the target build")
            }
        }
    }
    if found.truncated {
        println!("  (the search stopped early: the home folder has too many entries)");
    }
    changed
}

/// `bx-cli setup`: checks the given paths with the same rules as preflight and remembers them.
/// `--find` searches the home folder for whatever is not set. With no arguments it shows what
/// is saved, as present or missing, without printing a path.
fn cmd_setup(args: &[String]) -> ExitCode {
    let Some(path) = local_config_path() else {
        eprintln!("error: no HOME or XDG_CONFIG_HOME to keep local settings in");
        return ExitCode::FAILURE;
    };
    let mut config = read_local_config(&path);
    let mut i = 0;
    let mut changed = false;
    let mut find = false;
    while i < args.len() {
        if args[i] == "--find" {
            find = true;
            i += 1;
            continue;
        }
        let (key, check): (&str, SettingCheck) = match args[i].as_str() {
            "--target-exe" => (TARGET_EXE_KEY, check_target_exe),
            "--gdk-root" => (GDK_ROOT_KEY, check_gdk_root),
            "--ghidra-results" => (GHIDRA_RESULTS_KEY, check_ghidra_results),
            "--dxc-dir" => (DXC_DIR_KEY, check_dxc_dir),
            other => {
                eprintln!("error: unknown argument: {other}");
                return ExitCode::FAILURE;
            }
        };
        let Some(value) = args.get(i + 1) else {
            eprintln!("error: {} needs a path", args[i]);
            return ExitCode::FAILURE;
        };
        // Saved as an absolute path, so it means the same thing from every directory.
        let absolute = fs::canonicalize(value).unwrap_or_else(|_| PathBuf::from(value));
        let absolute = absolute.to_string_lossy().into_owned();
        if let Err(why) = check(Some(&absolute)) {
            eprintln!("error: {} was not saved: {why}", args[i]);
            return ExitCode::FAILURE;
        }
        config.insert(key.to_owned(), absolute);
        changed = true;
        i += 2;
    }
    if find {
        changed |= find_materials(&mut config);
    }
    if changed && let Err(e) = write_local_config(&path, &config) {
        eprintln!("error: could not save local settings: {e}");
        return ExitCode::FAILURE;
    }
    let state = |key: &str, check: SettingCheck| match config.get(key) {
        Some(value) => check(Some(value)).unwrap_or_else(|why| format!("saved, but {why}")),
        None => "not set".to_owned(),
    };
    println!(
        "Local settings ({}):",
        if changed { "saved" } else { "unchanged" }
    );
    println!(
        "  target build : {}",
        state(TARGET_EXE_KEY, check_target_exe)
    );
    println!("  GDK          : {}", state(GDK_ROOT_KEY, check_gdk_root));
    println!(
        "  Ghidra results: {}",
        state(GHIDRA_RESULTS_KEY, check_ghidra_results)
    );
    println!("  DXC          : {}", state(DXC_DIR_KEY, check_dxc_dir));
    println!("They are kept outside the repository. Run `bx-cli preflight` to check everything.");
    ExitCode::SUCCESS
}

/// The target build: the setting must name a readable PE file.
fn check_target_exe(value: Option<&str>) -> Result<String, String> {
    let path = value.filter(|v| !v.is_empty()).ok_or(
        "not set; run `bx-cli setup --find`, or `bx-cli setup --target-exe <path to the target build's executable>`",
    )?;
    let mut magic = [0u8; 2];
    let read = fs::File::open(path).and_then(|mut f| std::io::Read::read_exact(&mut f, &mut magic));
    match read {
        Ok(()) if &magic == b"MZ" => Ok("present".to_owned()),
        Ok(()) => Err("the saved path does not name a Windows executable".to_owned()),
        Err(e) => Err(format!("the saved path cannot be read: {e}")),
    }
}

/// The Ghidra results: the setting must be a results folder (see [`ghidra_programs`]).
fn check_ghidra_results(value: Option<&str>) -> Result<String, String> {
    let root = value.filter(|v| !v.is_empty()).ok_or(
        "not set; run `bx-cli setup --find`, or `bx-cli setup --ghidra-results <folder with RUN_REPORT.md, exports/ and decompiled/>`",
    )?;
    match ghidra_programs(Path::new(root)) {
        Some(programs) => Ok(format!("present ({} programs analysed)", programs.len())),
        None => Err("that folder is not a Ghidra results folder (RUN_REPORT.md, exports/*/manifest.json, decompiled/)".to_owned()),
    }
}

/// Preflight's view of the Ghidra results: present, and covering the configured target build.
fn check_ghidra_for_target(results: Option<&str>, target: Option<&str>) -> Result<String, String> {
    let found = check_ghidra_results(results)?;
    match target.filter(|t| !t.is_empty()) {
        Some(target)
            if ghidra_covers(Path::new(results.unwrap_or_default()), Path::new(target)) =>
        {
            Ok(found)
        }
        Some(_) => {
            Err("the results do not cover the configured target build's executable".to_owned())
        }
        None => Err("cannot be matched: the target build is not set".to_owned()),
    }
}

/// Open-source DXC: the setting must be a folder that contains a PC `dxcompiler.dll`
/// exporting `DxcCreateInstance`.
fn check_dxc_dir(value: Option<&str>) -> Result<String, String> {
    let dir = value.filter(|v| !v.is_empty()).ok_or(
        "not set (optional; GDK dxcompiler.dll used as fallback, or run `bx-cli setup --dxc-dir <folder with dxcompiler.dll>`)",
    )?;
    let path = Path::new(dir);
    if !path.is_dir() {
        return Err("the saved path is not a folder".to_owned());
    }
    match gdk_libs::find_dxc(path) {
        Some(_) => Ok("present (dxcompiler.dll found)".to_owned()),
        None => Err("no PC dxcompiler.dll exporting DxcCreateInstance under it".to_owned()),
    }
}

/// The GDK: the setting must be a folder that contains the GDK's `d3d12_xs.h`.
fn check_gdk_root(value: Option<&str>) -> Result<String, String> {
    let root = value
        .filter(|v| !v.is_empty())
        .ok_or("not set; run `bx-cli setup --find`, or `bx-cli setup --gdk-root <folder that holds the GDK>`")?;
    let root = Path::new(root);
    if !root.is_dir() {
        return Err("the saved path is not a folder".to_owned());
    }
    match find_gdk_marker(root) {
        Some(_) => Ok(format!("present ({GDK_MARKER} found)")),
        None => Err(format!(
            "no {GDK_MARKER} under it: that folder does not hold the GDK"
        )),
    }
}

/// Free space on the volume holding `path`, in GiB.
fn free_gib(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: `c_path` is a valid NUL-terminated path and `stat` is a zeroed out-parameter
    // that statvfs fills on success.
    let stat = unsafe {
        let mut stat: libc::statvfs = std::mem::zeroed();
        (libc::statvfs(c_path.as_ptr(), &raw mut stat) == 0).then_some(stat)
    }?;
    Some(u64::from(stat.f_bavail).saturating_mul(stat.f_frsize) / (1 << 30))
}

const MIN_FREE_GIB: u64 = 10;

fn render_preflight(requirements: &[Requirement]) -> (String, bool) {
    let mut out = String::from("=== BetterXen Preflight ===\n");
    let mut ready = true;
    for (name, result) in requirements {
        match result {
            Ok(found) => {
                let _ = writeln!(out, "ok       {name:<22}: {found}");
            }
            Err(why) => {
                ready = false;
                let _ = writeln!(out, "MISSING  {name:<22}: {why}");
            }
        }
    }
    out.push_str(if ready {
        "Ready to work.\n"
    } else {
        "Not ready. Fix what you can yourself (AGENTS.md section 0, step 1): `bx-cli setup --find` for the \
         target build, the GDK and the Ghidra results, Homebrew for missing tools, your own scratch files for disk space. \
         Stop only for what is not on this machine.\n"
    });
    (out, ready)
}

/// `bx-cli preflight`: everything AGENTS.md section 0 requires before any work. Unlike `doctor`,
/// which only reports, this fails when something is missing.
fn cmd_preflight() -> ExitCode {
    let arch = run_capture("uname", &["-m"]).unwrap_or_default();
    let crossover = run_capture(
        "defaults",
        &[
            "read",
            "/Applications/CrossOver.app/Contents/Info.plist",
            "CFBundleShortVersionString",
        ],
    );
    let d3dmetal = Path::new(
        "/Applications/CrossOver.app/Contents/SharedSupport/CrossOver/lib64/apple_gptk/external/D3DMetal.framework",
    )
    .exists();
    let mingw = run_capture("which", &["x86_64-w64-mingw32-g++"]);
    let free = env::current_dir().ok().and_then(|dir| free_gib(&dir));
    let config = local_config_path()
        .map(|path| read_local_config(&path))
        .unwrap_or_default();
    let requirements: Vec<Requirement> = vec![
        (
            "Apple Silicon host",
            if arch == "arm64" {
                Ok(arch)
            } else {
                Err(format!("this host is '{arch}', not arm64"))
            },
        ),
        (
            "CrossOver",
            crossover.ok_or_else(|| "not installed".to_owned()),
        ),
        (
            "D3DMetal",
            if d3dmetal {
                Ok("present".to_owned())
            } else {
                Err("not found in CrossOver".to_owned())
            },
        ),
        (
            "mingw-w64 g++",
            mingw
                .map(|_| "present".to_owned())
                .ok_or_else(|| "missing (brew install mingw-w64)".to_owned()),
        ),
        (
            "Target build",
            check_target_exe(local_setting("BX_TARGET_EXE", TARGET_EXE_KEY, &config).as_deref()),
        ),
        (
            "GDK",
            check_gdk_root(local_setting("BX_GDK_ROOT", GDK_ROOT_KEY, &config).as_deref()),
        ),
        (
            "Ghidra results",
            check_ghidra_for_target(
                local_setting("BX_GHIDRA_RESULTS", GHIDRA_RESULTS_KEY, &config).as_deref(),
                local_setting("BX_TARGET_EXE", TARGET_EXE_KEY, &config).as_deref(),
            ),
        ),
        (
            "Free disk space",
            match free {
                Some(gib) if gib >= MIN_FREE_GIB => Ok(format!("{gib} GiB")),
                Some(gib) => Err(format!(
                    "{gib} GiB free; at least {MIN_FREE_GIB} GiB is needed"
                )),
                None => Err("could not be measured".to_owned()),
            },
        ),
    ];
    let (text, ready) = render_preflight(&requirements);
    print!("{text}");
    if ready {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn cmd_probe(path: &str) -> ExitCode {
    let data = match fs::read(path) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("error reading {path}: {e}");
            return ExitCode::FAILURE;
        }
    };
    let summary = match probe_pe32_plus(&data) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let total_syms: usize = summary.imports.values().map(Vec::len).sum();
    println!("ImageBase        : 0x{:x}", summary.image_base);
    println!("SizeOfImage      : {} bytes", summary.size_of_image);
    println!("EntryPoint RVA   : 0x{:x}", summary.entry_point_rva);
    println!("Sections         : {}", summary.section_count);
    println!(
        "Static Imports   : {} DLLs, {} symbols",
        summary.imports.len(),
        total_syms
    );

    let mut by_track: BTreeMap<ShimTrack, Vec<(&String, usize)>> = BTreeMap::new();
    for (dll, syms) in &summary.imports {
        by_track
            .entry(classify_dll(dll))
            .or_default()
            .push((dll, syms.len()));
    }
    for (track, dlls) in by_track {
        println!("\n[{track}] ({} DLLs):", dlls.len());
        for (dll, cnt) in dlls {
            println!("  - {dll} ({cnt})");
        }
    }
    ExitCode::SUCCESS
}

fn format_clwb_line(clwb_events: usize, clwb_trap_lower_bound: Option<u64>) -> String {
    if let Some(lower_bound) = clwb_trap_lower_bound {
        format!("clwb VEH traps     : at least {lower_bound} (sampled)")
    } else if clwb_events == 0 {
        "clwb VEH traps     : 0".to_string()
    } else {
        format!("clwb VEH samples   : {clwb_events}")
    }
}

fn format_amd_trap_line(name: &str, count: &TrapCount) -> String {
    let label = format!("{name} VEH traps");
    match count.lower_bound {
        Some(lower_bound) => format!("{label:<18} : at least {lower_bound} (sampled)"),
        None => format!("{label:<18} : {} samples", count.events),
    }
}

/// True when the log carried any shader-gate evidence. A log without it must render exactly as
/// it did before the gate summary existed.
fn has_shader_gate(summary: &TraceSummary) -> bool {
    summary.shader_gate.total > 0
        || !summary.shader_gaps.is_empty()
        || !summary.shader_bridge_missing.is_empty()
}

/// One `label : value` line in the same column as the other trace lines.
fn format_shader_line(label: &str, value: impl std::fmt::Display) -> String {
    format!("{label:<19} : {value}\n")
}

/// A titled block of `{count:5}x  {name}` lines, or nothing when there is nothing to count.
fn format_count_list(title: &str, counts: &BTreeMap<String, usize>) -> String {
    if counts.is_empty() {
        return String::new();
    }
    let mut out = format!("\n{title}:\n");
    for (name, count) in counts {
        let _ = writeln!(out, "  {count:5}x  {name}");
    }
    out
}

/// One `shader_d3dmetal_gap` record: the pipeline, stage, wave width it needs, and the 64-bit
/// atomic feature flags that made it a gap. Missing fields say `unknown` rather than being lost.
fn format_shader_gap_line(gap: &ShaderGap) -> String {
    format!(
        "  pso={} stage={} wave_lanes_min={} atomic64_flags={}\n",
        gap.pso.as_deref().unwrap_or("unknown"),
        gap.stage.as_deref().unwrap_or("unknown"),
        gap.wave_lanes_min.as_deref().unwrap_or("unknown"),
        gap.atomic64_flags.as_deref().unwrap_or("unknown"),
    )
}

/// One `(pso, stage)` group of gap records, with its count and every distinct constraint set
/// (#590). Missing fields say `unknown` rather than being lost.
fn format_shader_gap_group(group: &ShaderGapGroup) -> String {
    let mut out = format!(
        "  {:5}x  pso={} stage={}\n",
        group.count,
        group.pso.as_deref().unwrap_or("unknown"),
        group.stage.as_deref().unwrap_or("unknown"),
    );
    for variant in &group.variants {
        let _ = writeln!(
            out,
            "          wave_lanes_min={} atomic64_flags={} ({}x)",
            variant.wave_lanes_min.as_deref().unwrap_or("unknown"),
            variant.atomic64_flags.as_deref().unwrap_or("unknown"),
            variant.count,
        );
    }
    out
}

/// One line per gate record whose decision is not a pass, naming the pipeline,
/// stage, decision and HRESULT. These are the records a reader needs to find a
/// blocker; the counted breakdown alone does not say which pipeline failed
/// (#497 review point 5).
fn format_non_pass_decisions(gate: &bx_telemetry::ShaderGateSummary) -> String {
    let failing: Vec<&bx_telemetry::ShaderGateRecord> = gate
        .records
        .iter()
        .filter(|record| {
            record
                .decision
                .as_deref()
                .is_some_and(|decision| !decision.starts_with("pass_"))
        })
        .collect();
    if failing.is_empty() {
        return String::new();
    }
    let mut out = format!("\nNon-pass pipeline decisions ({}):\n", failing.len());
    for record in failing {
        let _ = writeln!(
            out,
            "  pso={} stage={} decision={} hr={}",
            record.pso.as_deref().unwrap_or("unknown"),
            record.stage.as_deref().unwrap_or("unknown"),
            record.decision.as_deref().unwrap_or("unknown"),
            record.hr.as_deref().unwrap_or("unknown"),
        );
    }
    out
}

/// The shader-gate section, or an empty string for a log with no gate evidence.
fn format_shader_gate_section(summary: &TraceSummary) -> String {
    if !has_shader_gate(summary) {
        return String::new();
    }
    let gate = &summary.shader_gate;
    let mut out = String::from("\nShader gate:\n");
    out.push_str(&format_shader_line("shader_gate records", gate.total));
    if gate.unparsed > 0 {
        out.push_str(&format_shader_line("unparsed details", gate.unparsed));
    }
    if gate.missing_decision > 0 {
        out.push_str(&format_shader_line(
            "records w/o decision",
            gate.missing_decision,
        ));
    }
    out.push_str(&format_count_list("decisions", &gate.decisions));
    out.push_str(&format_count_list("kinds", &gate.kinds));
    out.push_str(&format_count_list("stages", &gate.stages));
    out.push_str(&format_non_pass_decisions(gate));
    if !summary.shader_gaps.is_empty() {
        let _ = writeln!(out, "\nD3DMetal gaps ({}):", summary.shader_gaps.len());
        for gap in &summary.shader_gaps {
            out.push_str(&format_shader_gap_line(gap));
        }
        // #590: the same records grouped by pipeline and stage, so a reader can tell which
        // pipelines are created-but-not-run. Additive: the per-record list above is unchanged.
        let _ = writeln!(
            out,
            "\nD3DMetal gaps by kind/stage ({}):",
            summary.shader_gap_groups.len()
        );
        for group in &summary.shader_gap_groups {
            out.push_str(&format_shader_gap_group(group));
        }
        if summary.shader_gaps_missing_identity > 0 {
            out.push_str(&format_shader_line(
                "gaps w/o pso/stage",
                summary.shader_gaps_missing_identity,
            ));
        }
        if summary.shader_gaps_missing_constraints > 0 {
            out.push_str(&format_shader_line(
                "gaps w/o constraints",
                summary.shader_gaps_missing_constraints,
            ));
        }
    }
    if !summary.shader_bridge_missing.is_empty() {
        let _ = writeln!(
            out,
            "\nShader bridge missing ({}):",
            summary.shader_bridge_missing.len()
        );
        for message in &summary.shader_bridge_missing {
            let _ = writeln!(out, "  {message}");
        }
    }
    out
}

fn cmd_trace(path: &str) -> ExitCode {
    let text = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error reading {path}: {e}");
            return ExitCode::FAILURE;
        }
    };
    print!("{}", render_trace(&text));
    ExitCode::SUCCESS
}

fn render_trace(text: &str) -> String {
    let mut out = String::new();
    let summary = summarize_jsonl(text);
    let _ = writeln!(out, "Trace events       : {}", summary.total_lines);
    let _ = writeln!(
        out,
        "{}",
        format_clwb_line(summary.clwb_events, summary.clwb_trap_lower_bound)
    );
    for (name, count) in &summary.amd_traps {
        let _ = writeln!(out, "{}", format_amd_trap_line(name, count));
    }
    let _ = writeln!(out, "ADX illegal ops    : {}", summary.adx_errors);
    if !summary.unhandled_exceptions.is_empty() {
        let _ = writeln!(
            out,
            "\nUnhandled exceptions ({}):",
            summary.unhandled_exceptions.len()
        );
        for crash in &summary.unhandled_exceptions {
            let _ = writeln!(
                out,
                "  code={} module_base={} + RVA={} RIP={}",
                crash.exception_code.as_deref().unwrap_or("unknown"),
                crash.module_base.as_deref().unwrap_or("unknown"),
                crash.rva.as_deref().unwrap_or("unknown"),
                crash.rip.as_deref().unwrap_or("unknown"),
            );
        }
    }
    if !summary.breakpoint_exceptions.is_empty() {
        let _ = writeln!(
            out,
            "\nBreakpoint/assert exceptions, first chance ({}):",
            summary.breakpoint_exceptions.len()
        );
        for hit in &summary.breakpoint_exceptions {
            let _ = writeln!(
                out,
                "  code={} {} + RVA={} (module_base={} address={})",
                hit.exception_code.as_deref().unwrap_or("unknown"),
                hit.module.as_deref().unwrap_or("?"),
                hit.rva.as_deref().unwrap_or("unknown"),
                hit.module_base.as_deref().unwrap_or("unknown"),
                hit.address.as_deref().unwrap_or("unknown"),
            );
        }
        // Any record at the cap counts: concurrent threads, or several processes appending to one
        // log, can write the capped record before a lower-numbered one.
        if let Some(limit) =
            summary
                .breakpoint_exceptions
                .iter()
                .find_map(|hit| match (hit.record, hit.limit) {
                    (Some(record), Some(limit)) if limit > 0 && record >= limit => Some(limit),
                    _ => None,
                })
        {
            let _ = writeln!(
                out,
                "  cap of {limit} records reached; later breakpoints were not recorded"
            );
        }
    }
    if !summary.unimpl_apis.is_empty() {
        let _ = writeln!(out, "\nUnimplemented APIs:");
        for (api, count) in &summary.unimpl_apis {
            let _ = writeln!(out, "  {count:5}x  {api}");
        }
    }
    if !summary.unimpl_vtables.is_empty() {
        let _ = writeln!(out, "\nUnimplemented COM vtable slots:");
        for (slot, count) in &summary.unimpl_vtables {
            let _ = writeln!(out, "  {count:5}x  {slot}");
        }
    }
    out.push_str(&format_shader_gate_section(&summary));
    out
}

fn unix_to_wine_z_path(path: &Path) -> String {
    let s = path.to_string_lossy();
    format!("Z:{}", s.replace('/', "\\"))
}

fn collect_isolated_host_env<F>(mut lookup: F) -> BTreeMap<String, String>
where
    F: FnMut(&str) -> Option<String>,
{
    let mut env_map = BTreeMap::new();
    env_map.insert("PATH".to_string(), SAFE_CHILD_PATH.to_string());
    for &key in HOST_ENV_ALLOWLIST.iter().chain(DIAGNOSTIC_ENV_ALLOWLIST) {
        if let Some(val) = lookup(key) {
            env_map.insert(key.to_string(), val);
        }
    }
    env_map
}

#[derive(Debug)]
struct RunArgs {
    exe: PathBuf,
    /// Arguments after `--exe <path>` that are passed to the guest executable
    /// verbatim (e.g. `--omit-compute-wait` for the multi-queue fixture).
    guest_args: Vec<String>,
    shims_dir: PathBuf,
    profile: String,
    bottle: Option<String>,
    prefix: Option<PathBuf>,
    log: Option<PathBuf>,
    inherit_env: bool,
    timeout: Option<Duration>,
    backend: Option<String>,
    gdk_libraries: Option<bool>,
}

fn parse_run_args(args: &[String]) -> Result<RunArgs, String> {
    let mut exe_path: Option<PathBuf> = None;
    let mut shims_dir = PathBuf::from("build-shims/bin");
    let mut profile = String::from("lockhart");
    let mut bottle: Option<String> = None;
    let mut wine_prefix: Option<PathBuf> = None;
    let mut log_file: Option<PathBuf> = None;
    let mut inherit_env = false;
    let mut timeout = None;
    let mut backend: Option<String> = None;
    let mut gdk_libraries: Option<bool> = None;

    let mut guest_args: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--exe" if i + 1 < args.len() => {
                exe_path = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--" => {
                // Everything after `--` belongs to the guest, not bx-cli.
                guest_args = args[i + 1..].to_vec();
                break;
            }
            "--shims" if i + 1 < args.len() => {
                shims_dir = PathBuf::from(&args[i + 1]);
                i += 2;
            }
            "--profile" if i + 1 < args.len() => {
                profile = args[i + 1].clone();
                i += 2;
            }
            "--bottle" if i + 1 < args.len() => {
                bottle = Some(args[i + 1].clone());
                i += 2;
            }
            "--prefix" if i + 1 < args.len() => {
                wine_prefix = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--log" if i + 1 < args.len() => {
                log_file = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--timeout" if i + 1 < args.len() => {
                let seconds: u64 = args[i + 1]
                    .parse()
                    .ok()
                    .filter(|s| *s > 0)
                    .ok_or("--timeout needs a whole number of seconds above 0")?;
                timeout = Some(Duration::from_secs(seconds));
                i += 2;
            }
            "--backend" if i + 1 < args.len() => {
                let name = args[i + 1].clone();
                if !BACKENDS.contains(&name.as_str()) {
                    return Err(format!(
                        "unknown backend {name:?}; use one of {}",
                        BACKENDS.join(", ")
                    ));
                }
                backend = Some(name);
                i += 2;
            }
            "--inherit-env" => {
                inherit_env = true;
                i += 1;
            }
            "--gdk-libraries" => {
                gdk_libraries = Some(true);
                i += 1;
            }
            "--no-gdk-libraries" => {
                gdk_libraries = Some(false);
                i += 1;
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    if let Some(name) = &bottle
        && (name.is_empty() || name.starts_with(['-', '.']) || name.contains('/'))
    {
        return Err(format!("invalid bottle name {name:?}"));
    }
    if backend.is_some() && bottle.is_none() {
        // A bare prefix loads Wine's own D3D12 whatever CX_GRAPHICS_BACKEND says (observed on
        // CrossOver 26.3), so accepting it would claim a backend that is not in use.
        return Err("--backend needs --bottle; a bare prefix cannot be made to use it".into());
    }
    Ok(RunArgs {
        exe: exe_path.ok_or("error: --exe <path> is required")?,
        guest_args,
        shims_dir,
        profile,
        bottle,
        prefix: wine_prefix,
        log: log_file,
        inherit_env,
        timeout,
        backend,
        gdk_libraries,
    })
}

/// Asks CrossOver's installed `CXBottle` module where `--bottle` points, so cleanup targets the
/// prefix the launch uses. `bin/wine` searches `CX_BOTTLE_PATH`, configured paths and managed
/// bottles, so a fixed directory would be wrong for some bottles.
const BOTTLE_PREFIX_QUERY: &str = r#"
use lib "$ENV{CX_ROOT}/lib/perl";
require CXBottle;
CXBottle::get_crossover_config();
my ($scope, $found) = CXBottle::setup_bottle_wineprefix(undef);
die "$@\n" unless defined $scope;
print $ENV{WINEPREFIX};
"#;

/// The environment `bin/wine` starts from, shared by the launch and the bottle lookup.
fn apply_host_env(command: &mut Command, inherit_env: bool) {
    if !inherit_env {
        command.env_clear();
        for (k, v) in collect_isolated_host_env(|k| env::var(k).ok()) {
            command.env(k, v);
        }
    }
    // Inherited values must not point the launcher at a different bottle than cleanup does.
    command.env_remove("WINEPREFIX").env_remove("CX_BOTTLE");
}

fn resolve_bottle_prefix(
    cx_root: &Path,
    mut command: Command,
    name: &str,
) -> Result<PathBuf, String> {
    let output = command
        .env("CX_ROOT", cx_root)
        .env("CX_BOTTLE", name)
        .args(["-e", BOTTLE_PREFIX_QUERY])
        .output()
        .map_err(|e| format!("cannot ask CrossOver where bottle {name:?} is: {e}"))?;
    let path = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    if !output.status.success() || !path.is_absolute() || !path.is_dir() {
        return Err(format!(
            "CrossOver cannot locate bottle {name:?}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(path)
}

fn resolve_bottle_prefix_with_host_env(
    cx_root: &Path,
    name: &str,
    inherit_env: bool,
) -> Result<PathBuf, String> {
    let mut query = Command::new("/usr/bin/perl");
    apply_host_env(&mut query, inherit_env);
    resolve_bottle_prefix(cx_root, query, name)
}

/// Collects the prefixes that cleanup must stop. Re-resolving a named bottle after launch catches
/// the case where a managed-only bottle caused CrossOver's `bin/wine` to create and launch inside
/// a new private stub bottle.
fn cleanup_prefixes_for_stop<F>(
    initial_prefix: &Path,
    bottle: Option<&str>,
    mut re_resolve: F,
) -> Result<Vec<PathBuf>, String>
where
    F: FnMut(&str) -> Result<PathBuf, String>,
{
    let mut prefixes = Vec::new();
    if let Some(name) = bottle {
        let current = re_resolve(name)?;
        prefixes.push(current);
    }
    if !prefixes.iter().any(|p| p == initial_prefix) {
        prefixes.push(initial_prefix.to_path_buf());
    }
    Ok(prefixes)
}

/// The prefix a named bottle resolves to now, if that is no longer `staged_prefix`.
///
/// For a managed-only bottle CrossOver's `bin/wine` may create a private stub bottle and launch
/// the guest there. Shims staged before launch then sit in a prefix the guest never used; this
/// detects that so the run can say so instead of reporting "staged" (#474).
fn staging_prefix_mismatch<F>(
    staged_prefix: &Path,
    bottle: Option<&str>,
    mut re_resolve: F,
) -> Result<Option<PathBuf>, String>
where
    F: FnMut(&str) -> Result<PathBuf, String>,
{
    let Some(name) = bottle else {
        return Ok(None);
    };
    let current = re_resolve(name)?;
    let same = |a: &Path, b: &Path| {
        a == b || matches!((fs::canonicalize(a), fs::canonicalize(b)), (Ok(x), Ok(y)) if x == y)
    };
    Ok((!same(&current, staged_prefix)).then_some(current))
}

/// What is left of `--timeout` for the guest after initialization took `used`. `Ok(None)` means
/// no limit. An error means initialization used all of it: the guest must not be started only to
/// be reported as timed out, as if it had hung (#474).
fn guest_time_left(timeout: Option<Duration>, used: Duration) -> Result<Option<Duration>, String> {
    match timeout {
        None => Ok(None),
        Some(limit) if used < limit => Ok(Some(limit - used)),
        Some(limit) => Err(format!(
            "initialization (prefix setup and shim staging) took {:.1}s and used the whole \
             --timeout of {:.1}s; the guest was not started",
            used.as_secs_f64(),
            limit.as_secs_f64()
        )),
    }
}

/// `bin/wine` deletes an inherited `WINEDLLOVERRIDES` and applies the bottle's
/// `[EnvironmentVariables]` over what it is given, so bottle mode passes both as options.
fn bottle_options(backend: Option<&str>) -> Vec<String> {
    let mut options = vec!["--dll".to_string(), SHIM_DLL_OVERRIDES.to_string()];
    if let Some(backend) = backend {
        options.push("--env".to_string());
        options.push(format!("CX_GRAPHICS_BACKEND={backend}"));
    }
    options
}

/// The CrossOver Wine environment for a bare `--prefix` (bottles get theirs from `bin/wine`).
fn apply_prefix_env(command: &mut Command, cx_root: &Path, prefix: &Path, wineloader: &Path) {
    command
        .env("WINEPREFIX", prefix)
        .env("WINESERVER", cx_root.join("bin/wineserver"))
        .env("WINELOADER", wineloader)
        .env(
            "WINEDLLPATH",
            format!(
                "{}:{}",
                cx_root.join("lib/wine").display(),
                cx_root.join("lib64/wine").display()
            ),
        )
        .env(
            "DYLD_FALLBACK_LIBRARY_PATH",
            format!(
                "{}:{}:/usr/lib",
                cx_root.join("lib64").display(),
                cx_root.join("lib").display()
            ),
        );
}

/// Writes one diagnostic line to stderr. A closed pipe or hung-up terminal is ignored: unlike
/// `eprintln!`, this cannot panic and so cannot cut a run's cleanup short (#461).
fn diag(message: impl std::fmt::Display) {
    let _ = writeln!(std::io::stderr(), "{message}");
}

/// Runs `cleanup` and only then reports the stop and any cleanup failures to `out`, ignoring
/// write errors. True if cleanup reported a failure.
///
/// Cleanup comes first so that nothing about the diagnostic stream (Ctrl-C through `| tee`, a
/// closed terminal) can prevent the environment from being stopped (#461).
fn report_stop(
    stop: Stop,
    cleanup: impl FnOnce() -> Vec<String>,
    out: &mut dyn std::io::Write,
) -> bool {
    let failures = cleanup();
    let _ = match stop {
        Stop::TimedOut => writeln!(out, "timed out; stopped the environment"),
        Stop::Signalled(signal) => {
            writeln!(out, "received signal {signal}; stopped the environment")
        }
    };
    for failure in &failures {
        let _ = writeln!(out, "{failure}");
    }
    !failures.is_empty()
}

/// Stops the environment's `wineserver` after a timeout or signal, then reports it. True if
/// cleanup failed.
fn stop_environment(
    stop: Stop,
    cx_root: &Path,
    environment_dir: &Path,
    bottle: Option<&str>,
    inherit_env: bool,
) -> bool {
    let cleanup = || {
        let server_env: Vec<(String, String)> = collect_isolated_host_env(|k| env::var(k).ok())
            .into_iter()
            .collect();
        let mut failures = Vec::new();
        let prefixes_to_stop = match cleanup_prefixes_for_stop(environment_dir, bottle, |name| {
            resolve_bottle_prefix_with_host_env(cx_root, name, inherit_env)
        }) {
            Ok(prefixes) => prefixes,
            Err(e) => {
                failures.push(format!("cleanup failed to re-resolve bottle prefix: {e}"));
                vec![environment_dir.to_path_buf()]
            }
        };
        for prefix in &prefixes_to_stop {
            if let Err(e) =
                supervise::stop_server(&cx_root.join("bin/wineserver"), prefix, &server_env)
            {
                failures.push(format!(
                    "cleanup failed, programs may still be running: {e}"
                ));
            }
        }
        failures
    };
    report_stop(stop, cleanup, &mut std::io::stderr())
}

/// How many trailing bytes of a log are remembered to recognize it again after the run.
const LOG_MARK_TAIL: u64 = 256;

/// What a trace log was before the run: which file, how long, and how it ended.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LogMark {
    /// Device and inode of the file.
    identity: (u64, u64),
    len: u64,
    /// The last bytes before `len` (up to [`LOG_MARK_TAIL`]).
    tail: Vec<u8>,
}

/// Opens `path` for reading only if it is a regular file.
///
/// `--log` can name anything. Opening a FIFO nobody writes to, or reading a terminal to its end,
/// would block the run before the guest starts or after it has finished, so the open never
/// waits and anything that is not a regular file is treated as having no log to summarize.
fn open_regular_log(path: &Path) -> Option<(fs::File, fs::Metadata)> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    // Checked on the open handle, so the file cannot be swapped between the check and the read.
    let meta = file.metadata().ok()?;
    meta.is_file().then_some((file, meta))
}

/// The mark of the log at `path`, or `None` if there is no readable regular-file log yet.
fn log_mark(path: &Path) -> Option<LogMark> {
    use std::io::{Read, Seek, SeekFrom};
    use std::os::unix::fs::MetadataExt;
    let (mut file, meta) = open_regular_log(path)?;
    let len = meta.len();
    let tail_len = len.min(LOG_MARK_TAIL);
    file.seek(SeekFrom::Start(len - tail_len)).ok()?;
    let mut tail = Vec::new();
    file.take(tail_len).read_to_end(&mut tail).ok()?;
    Some(LogMark {
        identity: (meta.dev(), meta.ino()),
        len,
        tail,
    })
}

/// A log's identity and contents, read through one open file so the two cannot disagree.
fn read_log(path: &Path) -> Option<((u64, u64), Vec<u8>)> {
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    let (mut file, meta) = open_regular_log(path)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    Some(((meta.dev(), meta.ino()), bytes))
}

/// The part of a trace log that this run added, given the log's mark from before the run.
///
/// The old length is used as an offset only when the log is still the same file and still holds
/// the same bytes just before that offset. A log that was replaced or rewritten during the run,
/// whatever its new size, is new in full, as is a log that did not exist before.
fn appended_since<'a>(bytes: &'a [u8], identity: (u64, u64), before: Option<&LogMark>) -> &'a [u8] {
    let Some(mark) = before else {
        return bytes;
    };
    let appended = usize::try_from(mark.len).ok().and_then(|start| {
        let old_end = bytes.get(..start)?;
        (mark.identity == identity && old_end.ends_with(&mark.tail)).then(|| &bytes[start..])
    });
    appended.unwrap_or(bytes)
}

/// The part of `elapsed` wall-clock time that counts against `--timeout`: everything except the
/// `suspended` time spent stopped by Ctrl-Z, whichever phase of the run that fell in.
fn active_time(elapsed: Duration, suspended: Duration) -> Duration {
    elapsed.saturating_sub(suspended)
}

fn cmd_run(args: &[String]) -> ExitCode {
    let run = match parse_run_args(args) {
        Ok(run) => run,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let RunArgs {
        exe,
        guest_args,
        shims_dir,
        profile,
        bottle,
        prefix: wine_prefix,
        log: log_file,
        inherit_env,
        timeout,
        backend,
        gdk_libraries,
    } = run;

    let cx_root = Path::new("/Applications/CrossOver.app/Contents/SharedSupport/CrossOver");
    let wine_wrapper = cx_root.join("bin/wine");
    let wineloader = cx_root.join("bin/wineloader");
    if !wineloader.exists() {
        eprintln!("error: CrossOver not found under /Applications/CrossOver.app");
        return ExitCode::FAILURE;
    }

    let mut abs_shims = fs::canonicalize(&shims_dir).unwrap_or(shims_dir);
    let abs_exe = fs::canonicalize(&exe).unwrap_or(exe);

    // Runtime texture and shader-compiler libraries (gdk_libs.rs, ADR 0010): staged for the
    // configured target build, or with --gdk-libraries. Open-source DXC (`--dxc-dir` /
    // `BX_DXC_DIR`) takes precedence for `dxcompiler.dll`, with the GDK as fallback.
    let config = local_config_path()
        .map(|p| read_local_config(&p))
        .unwrap_or_default();
    let is_target = local_setting("BX_TARGET_EXE", TARGET_EXE_KEY, &config)
        .and_then(|t| fs::canonicalize(t).ok())
        .is_some_and(|t| t == abs_exe);
    let mut gdk_shims_dir: Option<PathBuf> = None;
    if gdk_libraries.unwrap_or(is_target) {
        let dxc_dir = local_setting("BX_DXC_DIR", DXC_DIR_KEY, &config);
        let gdk_root = local_setting("BX_GDK_ROOT", GDK_ROOT_KEY, &config);
        if dxc_dir.is_none() && gdk_root.is_none() {
            diag(
                "warning: GDK texture libraries and DXC not staged: neither GDK nor DXC configured (bx-cli setup --find / --dxc-dir)",
            );
        } else {
            let libs = gdk_libs::resolve(
                dxc_dir.as_deref().map(Path::new),
                gdk_root.as_deref().map(Path::new),
            );
            let dxc_from_oss = dxc_dir
                .as_deref()
                .is_some_and(|dir| libs.dxc.as_ref().is_some_and(|p| p.starts_with(dir)));
            let out = env::temp_dir().join(format!("bx-gdk-shims-{}", std::process::id()));
            match gdk_libs::merge_shims(&abs_shims, &libs, &out) {
                Ok(bcpack) => {
                    let state = |found: bool| if found { "staged" } else { "not found" };
                    let dxc_state = if libs.dxc.is_none() {
                        "not found"
                    } else if dxc_from_oss {
                        "staged (open-source)"
                    } else {
                        "staged (GDK fallback)"
                    };
                    diag(format_args!(
                        "bx-cli: runtime libraries: XG {}, BCPack {}, DXC {}",
                        state(libs.xg.is_some()),
                        state(bcpack.is_some()),
                        dxc_state
                    ));
                    // `merge_shims` writes BCPack.dll into `out`, and `out` becomes the
                    // staged shims directory, so that handle is already reachable there.
                    drop(bcpack);
                    abs_shims = out.clone();
                    gdk_shims_dir = Some(out);
                }
                Err(e) => diag(format_args!(
                    "warning: GDK texture libraries not staged: {e}"
                )),
            }
        }
    }
    struct RemoveOnDrop(Option<PathBuf>);
    impl Drop for RemoveOnDrop {
        fn drop(&mut self) {
            if let Some(dir) = &self.0 {
                let _ = fs::remove_dir_all(dir);
            }
        }
    }
    let _gdk_shims_cleanup = RemoveOnDrop(gdk_shims_dir);
    let wine_shims_path = unix_to_wine_z_path(&abs_shims);

    let resolved_prefix =
        wine_prefix.unwrap_or_else(|| PathBuf::from("/tmp/betterxen-wine-prefix"));

    // The environment a timeout or signal has to stop.
    let environment_dir = match &bottle {
        Some(name) => match resolve_bottle_prefix_with_host_env(cx_root, name, inherit_env) {
            Ok(path) => path,
            Err(e) => {
                eprintln!("error: {e}");
                return ExitCode::FAILURE;
            }
        },
        None => resolved_prefix.clone(),
    };

    // Handled from here on, so that prefix initialization is cleaned up like the guest is.
    supervise::install_signal_handlers();
    let started = Instant::now();

    // Drive links are prefix-global. Keep them stable until this guest exits so another bx-cli
    // process cannot retarget G: underneath a running title. Taken before system32 staging, so
    // a run refused here has not touched the shared prefix. Runs sharing a prefix are therefore
    // serial: a second launcher on the same prefix is refused while the first is running.
    let _drive_lock = match drives::lock_drive_mappings(&environment_dir) {
        Ok(lock) => lock,
        Err(e) => {
            diag(format_args!("error: {e}"));
            return ExitCode::FAILURE;
        }
    };

    // #457: shims loaded with LOAD_LIBRARY_SEARCH_SYSTEM32 never see WINEPATH, so they are
    // copied into the environment's system32 first. A bare prefix is initialized for that.
    let system32 = stage::system32_dir(&environment_dir);
    if bottle.is_none() && !system32.is_dir() && stage::has_system32_shims(&abs_shims) {
        let _ = fs::create_dir_all(&resolved_prefix);
        let mut boot = Command::new(&wineloader);
        boot.args(["wineboot", "--init"]);
        apply_host_env(&mut boot, inherit_env);
        apply_prefix_env(&mut boot, cx_root, &resolved_prefix, &wineloader);
        boot.env("WINEDEBUG", "-all");
        match supervise::supervise(boot, timeout, supervise::received_signal) {
            Ok(Outcome::Exited(st)) if st.success() => {}
            Ok(Outcome::Exited(st)) => {
                diag(format_args!(
                    "error: wineboot --init failed for {}: {st}",
                    resolved_prefix.display()
                ));
                return ExitCode::FAILURE;
            }
            Ok(outcome @ Outcome::Stopped(stop)) => {
                let failed = stop_environment(stop, cx_root, &environment_dir, None, inherit_env);
                let code = outcome.exit_code();
                return ExitCode::from(if failed { code.max(1) } else { code });
            }
            Err(e) => {
                diag(format_args!(
                    "error: cannot run wineboot for {}: {e}",
                    resolved_prefix.display()
                ));
                return ExitCode::FAILURE;
            }
        }
    }
    let mut staged_names: Vec<String> = Vec::new();
    match stage::stage_system32(&abs_shims, &system32) {
        Ok(staged) => {
            for item in &staged {
                if let stage::Staged::Copied(path)
                | stage::Staged::Replaced(path)
                | stage::Staged::ReplacedWineStub(path)
                | stage::Staged::Unchanged(path) = item
                    && let Some(name) = path.file_name()
                {
                    staged_names.push(name.to_string_lossy().into_owned());
                }
                diag(format_args!("bx-cli: {}", item.describe()));
            }
        }
        Err(e) => {
            let hint = if bottle.is_some() && !system32.is_dir() {
                " (start the bottle once so CrossOver creates it)"
            } else {
                ""
            };
            diag(format_args!(
                "error: cannot stage system32 shims: {e}{hint}"
            ));
            return ExitCode::FAILURE;
        }
    }

    // An Xbox title opens its package on G: and writes temporary files to T:. A missing drive
    // only matters to such a title, so it is reported and the run goes on.
    match abs_exe.parent() {
        Some(package_dir) => match drives::map_xbox_drives(&environment_dir, package_dir) {
            Ok(mappings) => {
                for mapping in &mappings {
                    match mapping {
                        drives::Mapping::Foreign { .. } => diag(mapping.describe()),
                        _ => diag(format_args!("bx-cli: {}", mapping.describe())),
                    }
                }
            }
            Err(e) => diag(format_args!(
                "warning: Xbox drives G: and T: not mapped: {e}"
            )),
        },
        None => diag("warning: Xbox drive G: not mapped: the executable has no parent directory"),
    }

    let mut cmd = if let Some(ref bname) = bottle {
        let mut c = Command::new(&wine_wrapper);
        c.args(["--bottle", bname])
            .args(bottle_options(backend.as_deref()))
            .arg(&abs_exe)
            .args(&guest_args);
        c
    } else {
        let _ = fs::create_dir_all(&resolved_prefix);
        let mut c = Command::new(&wineloader);
        c.arg(&abs_exe).args(&guest_args);
        c
    };

    apply_host_env(&mut cmd, inherit_env);

    if bottle.is_none() {
        apply_prefix_env(&mut cmd, cx_root, &resolved_prefix, &wineloader);
    }

    cmd.env("ROSETTA_ADVERTISE_AVX", "1")
        .env("WINEDLLOVERRIDES", SHIM_DLL_OVERRIDES)
        .env("WINEPATH", &wine_shims_path)
        .env("BX_PROFILE", &profile)
        .env("WINEDEBUG", "-all");

    let abs_log = log_file.map(|lf| {
        if lf.is_absolute() {
            lf
        } else {
            env::current_dir().unwrap_or_default().join(lf)
        }
    });
    if let Some(log) = &abs_log {
        cmd.env("BX_LOG_FILE", unix_to_wine_z_path(log));
    }
    let log_before = abs_log.as_deref().and_then(log_mark);

    // `--timeout` bounds the whole run, including any prefix initialization above, but not
    // time the run spent suspended in either phase.
    let active = active_time(started.elapsed(), supervise::suspended_time());
    let remaining = match guest_time_left(timeout, active) {
        Ok(remaining) => remaining,
        Err(e) => {
            diag(format_args!("timed out during initialization: {e}"));
            return ExitCode::from(124);
        }
    };
    let outcome = supervise::supervise(cmd, remaining, supervise::received_signal);
    let code = match &outcome {
        Ok(outcome) => outcome.exit_code(),
        Err(e) => {
            diag(format_args!("failed to run CrossOver wine: {e}"));
            1
        }
    };
    let mut cleanup_failed = false;
    match &outcome {
        Ok(Outcome::Exited(status)) if !status.success() => {
            diag(format_args!("guest exited with status: {status}"));
        }
        Ok(Outcome::Stopped(stop)) => {
            cleanup_failed = stop_environment(
                *stop,
                cx_root,
                &environment_dir,
                bottle.as_deref(),
                inherit_env,
            );
        }
        _ => {}
    }

    // Printed for failed and stopped runs too, which is when it matters most. The log is
    // appended to across runs, so only what this run added is summarized.
    if let Some(log) = &abs_log
        && let Some((identity, bytes)) = read_log(log)
    {
        let fresh = appended_since(&bytes, identity, log_before.as_ref());
        if !fresh.is_empty() {
            // Guest text may not be valid UTF-8; a summary is still worth printing. A closed
            // stdout must not turn into a panic after the run.
            let _ = write!(
                std::io::stdout(),
                "\nTrace summary of this run in {}:\n{}",
                log.display(),
                render_trace(&String::from_utf8_lossy(fresh))
            );
        }
    }
    // #474: the shims were staged into the prefix resolved before launch. If CrossOver launched
    // the bottle from a different prefix that does not expose them, the guest never saw them,
    // and the run must not pass quietly. A different prefix alone is not a failure: a private
    // stub of a managed bottle links its system32 entries back to the managed prefix.
    let mut staged_elsewhere = false;
    if !staged_names.is_empty() {
        match staging_prefix_mismatch(&environment_dir, bottle.as_deref(), |name| {
            resolve_bottle_prefix_with_host_env(cx_root, name, inherit_env)
        }) {
            Ok(None) => {}
            Ok(Some(launched)) => {
                let missing = stage::shims_not_visible_in(
                    &system32,
                    &stage::system32_dir(&launched),
                    &staged_names,
                );
                if missing.is_empty() {
                    diag(format_args!(
                        "bx-cli: bottle launched in {}; the shims staged in {} are visible there",
                        launched.display(),
                        environment_dir.display()
                    ));
                } else {
                    staged_elsewhere = true;
                    diag(format_args!(
                        "error: system32 shims were staged in {} but CrossOver launched the \
                         bottle in {}, where {} cannot be found as staged; the guest did not \
                         see them. Run again: staging will now use the prefix the bottle \
                         launches in",
                        environment_dir.display(),
                        launched.display(),
                        missing.join(", ")
                    ));
                }
            }
            Err(e) => diag(format_args!(
                "warning: cannot confirm which prefix the bottle launched in, so the staged \
                 system32 shims may not have been used: {e}"
            )),
        }
    }
    // The reason for the stop is kept; a failed cleanup or misplaced staging only turns success
    // into failure.
    ExitCode::from(if cleanup_failed || staged_elsewhere {
        code.max(1)
    } else {
        code
    })
}

/// A root signature layout from its short form: comma-separated parameters in order — `T` (a
/// descriptor table), `C<n>:<register>:<space>` (`n` constants), or `B:`, `S:` or `U:` followed by
/// `<register>:<space>` (a root CBV, SRV or UAV) — and a final `mem` when the signature sets
/// `D3D12XBOX_ROOT_SIGNATURE_FLAG_FORCE_MEMORY_BASED_ABI`. This is the form the ABI header
/// describes (`bx_shader_root_layout_t`), written down so a layout can be passed on a command line.
fn parse_root_layout(text: &str) -> Option<gfx10_translate::RootLayout> {
    use gfx10_translate::{RootKind, RootLayout, RootParameter};
    let mut layout = RootLayout::default();
    for item in text.split(',') {
        if item == "mem" {
            layout.memory_based = true;
            continue;
        }
        let mut fields = item.split(':');
        let head = fields.next()?;
        let (kind, values) = match head.split_at_checked(1)? {
            ("T", "") => (RootKind::Table, 0),
            ("C", n) => (RootKind::Constants, n.parse().ok()?),
            ("B", "") => (RootKind::Cbv, 0),
            ("S", "") => (RootKind::Srv, 0),
            ("U", "") => (RootKind::Uav, 0),
            _ => return None,
        };
        let mut number = || fields.next().map_or(Some(0), |v| v.parse().ok());
        let (register, space) = (number()?, number()?);
        // A table's own register and space are 0 in the ABI (its entries are numbered by
        // parameter), so a non-zero one is a caller mistake rather than something to ignore.
        if kind == RootKind::Table && (register != 0 || space != 0) {
            return None;
        }
        layout.parameters.push(RootParameter {
            kind,
            values,
            register,
            space,
        });
    }
    Some(layout)
}

/// `bx-cli shader translate <vs> <ps> --out <dir> [--root <layout>]`: translate a console VS/PS
/// pair to HLSL with `gfx10-translate` and write `vs.hlsl`, `ps.hlsl` and `layout.txt`.
///
/// `--root` describes the pipeline's root signature (see [`parse_root_layout`]); without it the
/// translation is the unrooted one.
fn cmd_shader_translate(args: &[String]) -> ExitCode {
    let mut vs: Option<&str> = None;
    let mut ps: Option<&str> = None;
    let mut out: Option<&str> = None;
    let mut root: Option<gfx10_translate::RootLayout> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--out" if i + 1 < args.len() => {
                out = Some(&args[i + 1]);
                i += 2;
            }
            "--root" if i + 1 < args.len() => {
                let Some(layout) = parse_root_layout(&args[i + 1]) else {
                    eprintln!(
                        "cannot read the root layout '{}'; it is the root parameters in order, \
                         e.g. T,S:0:0,C2:1:0,B:2:0[,mem]",
                        args[i + 1]
                    );
                    return ExitCode::FAILURE;
                };
                root = Some(layout);
                i += 2;
            }
            other if other.starts_with('-') => {
                eprintln!(
                    "unknown option {other}; usage: bx-cli shader translate <vs> <ps> --out <dir> \
                     [--root <layout>]"
                );
                return ExitCode::FAILURE;
            }
            other => {
                if vs.is_none() {
                    vs = Some(other);
                } else if ps.is_none() {
                    ps = Some(other);
                } else {
                    eprintln!("unexpected argument {other}");
                    return ExitCode::FAILURE;
                }
                i += 1;
            }
        }
    }
    let (Some(vs_path), Some(ps_path), Some(out_dir)) = (vs, ps, out) else {
        eprintln!("usage: bx-cli shader translate <vs> <ps> --out <dir> [--root <layout>]");
        return ExitCode::FAILURE;
    };
    let read = |what: &str, path: &str| match fs::read(path) {
        Ok(bytes) => Some(bytes),
        Err(e) => {
            eprintln!("error reading {what} {path}: {e}");
            None
        }
    };
    let (Some(vs_bytes), Some(ps_bytes)) = (read("vs", vs_path), read("ps", ps_path)) else {
        return ExitCode::FAILURE;
    };
    match gfx10_translate::translate_blobs_rooted(&vs_bytes, &ps_bytes, root.as_ref()) {
        Ok(translated) => {
            if let Err(e) = fs::create_dir_all(out_dir) {
                eprintln!("error creating {out_dir}: {e}");
                return ExitCode::FAILURE;
            }
            let write = |name: &str, contents: &str| -> bool {
                let path = Path::new(out_dir).join(name);
                match fs::write(&path, contents) {
                    Ok(()) => true,
                    Err(e) => {
                        eprintln!("error writing {}: {e}", path.display());
                        false
                    }
                }
            };
            let ok = write("vs.hlsl", &translated.vs_hlsl)
                && write("ps.hlsl", &translated.ps_hlsl)
                && write("layout.txt", &translated.layout);
            if !ok {
                return ExitCode::FAILURE;
            }
            println!("translated {vs_path} + {ps_path}");
            println!("  {}", Path::new(out_dir).join("vs.hlsl").display());
            println!("  {}", Path::new(out_dir).join("ps.hlsl").display());
            println!("  {}", Path::new(out_dir).join("layout.txt").display());
            for line in translated.layout.lines() {
                println!("layout: {line}");
            }
            ExitCode::SUCCESS
        }
        Err(reason) => {
            // A refusal is the translator working: say which instruction it could not
            // translate rather than writing HLSL that only looks translated.
            eprintln!("translate refused: {reason}");
            ExitCode::FAILURE
        }
    }
}

/// `bx-cli shader coverage <dir>`: rank what blocks translation across a folder of
/// `*_VS.*` / `*_PS.*` console shaders.
fn cmd_shader_coverage(dir: &str) -> ExitCode {
    match gfx10_translate::coverage::scan(Path::new(dir)) {
        Ok(coverage) => {
            println!(
                "shaders: {}  translated: {}  refused: {}",
                coverage.shaders,
                coverage.translated,
                coverage.shaders - coverage.translated
            );
            let ranked = coverage.ranked();
            if ranked.is_empty() {
                println!("no refusals");
                return ExitCode::SUCCESS;
            }
            println!("blockers (most frequent first):");
            for (blocker, count) in ranked {
                println!("  {count:>5}  {blocker}");
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("error scanning {dir}: {e}");
            ExitCode::FAILURE
        }
    }
}

fn cmd_shader(path: &str) -> ExitCode {
    let data = match fs::read(path) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("error reading {path}: {e}");
            return ExitCode::FAILURE;
        }
    };
    match inspect_dxbc(&data) {
        Ok(info) => {
            println!("Kind             : {:?}", info.kind);
            println!(
                "Stage / SM       : {:?} ({}.{})",
                info.stage, info.shader_model_major, info.shader_model_minor
            );
            println!("Container size   : {} bytes", info.container_size);
            println!("DXIL chunk       : {} bytes", info.dxil_size);
            println!(
                "ACCC chunk       : {} bytes (FSPX={})",
                info.accc_size, info.accc_is_fspx
            );
            println!("Root signature   : {}", info.has_root_signature);
            // M3-D1: report the resolved `dx.op.atomicBinOp` operations so a
            // run says *which* 64-bit atomics a container uses, not just that
            // it has some. This is structural parsing only: it does not
            // establish that D3DMetal can execute the atomic.
            match dxbc_accc::dxil_bitcode_bytes(&data) {
                Ok(Some(bitcode)) => {
                    match dxbc_accc::dxil_bitcode::inspect_bitcode_report(bitcode) {
                        Ok(report) => {
                            println!("64-bit atomics   : {:?}", report.support);
                            if !report.ops.is_empty() {
                                let names: Vec<String> = report
                                    .ops
                                    .iter()
                                    .map(|op| op.hlsl_name().to_string())
                                    .collect();
                                println!("  operations     : {}", names.join(", "));
                            }
                            if report.unresolved > 0 {
                                println!("  unresolved     : {}", report.unresolved);
                            }
                        }
                        Err(e) => println!("64-bit atomics   : bitcode reader error: {e}"),
                    }
                }
                Ok(None) => println!("64-bit atomics   : no DXIL bitcode"),
                Err(e) => println!("64-bit atomics   : DXIL header error: {e}"),
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// What a bare invocation of `bx-cli` should do. Split out from `main` so the
/// choice is testable without spawning a process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dispatch<'a> {
    /// An explicit `--help` / `-h` / `help`: usage on stdout, succeed.
    Help,
    /// Nothing was asked for: usage on stderr, fail as a usage error.
    NoArgs,
    /// An unrecognised subcommand: usage on stderr, fail.
    Unknown(&'a str),
    /// A real subcommand.
    Sub(&'a str),
}

impl<'a> Dispatch<'a> {
    fn classify(args: &'a [String]) -> Self {
        let Some(sub) = args.first() else {
            return Dispatch::NoArgs;
        };
        match sub.as_str() {
            "--help" | "-h" | "help" => Dispatch::Help,
            "doctor" | "probe" | "shader" | "setup" | "preflight" | "trace" | "run" => {
                Dispatch::Sub(sub.as_str())
            }
            _ => Dispatch::Unknown(sub.as_str()),
        }
    }

    /// True when the usage text goes to stdout rather than stderr.
    fn usage_on_stdout(self) -> bool {
        matches!(self, Dispatch::Help)
    }

    /// True when the invocation must not report success.
    fn is_usage_error(self) -> bool {
        matches!(self, Dispatch::NoArgs | Dispatch::Unknown(_))
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let dispatch = Dispatch::classify(&args);
    if dispatch.usage_on_stdout() {
        print!("{}", usage_text());
    } else if dispatch.is_usage_error() {
        eprint!("{}", usage_text());
    }
    match dispatch {
        Dispatch::Help => ExitCode::SUCCESS,
        Dispatch::NoArgs | Dispatch::Unknown(_) => ExitCode::FAILURE,
        Dispatch::Sub(sub) => match sub {
            "doctor" => cmd_doctor(),
            "probe" if args.len() >= 2 => cmd_probe(&args[1]),
            // `translate`/`coverage` are subcommands, not blob paths: match on args[1]
            // alone so a missing argument prints that subcommand's usage rather than
            // being opened as a file named "translate".
            "shader" if args.len() >= 2 && args[1] == "translate" => {
                cmd_shader_translate(&args[2..])
            }
            "shader" if args.len() >= 2 && args[1] == "coverage" => {
                cmd_shader_coverage(args.get(2).map_or("", String::as_str))
            }
            "shader" if args.len() >= 2 => cmd_shader(&args[1]),
            "setup" => cmd_setup(&args[1..]),
            "preflight" => cmd_preflight(),
            "trace" if args.len() >= 2 => cmd_trace(&args[1]),
            "run" => cmd_run(&args[1..]),
            // Only reachable when a subcommand that needs an argument got none.
            _ => {
                eprint!("{}", usage_text());
                ExitCode::FAILURE
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stream whose reader is gone: every write fails, as with EPIPE or EIO.
    struct ClosedStream<'a> {
        cleanup_done: &'a std::cell::Cell<bool>,
        writes_before_cleanup: usize,
        writes: usize,
    }

    impl std::io::Write for ClosedStream<'_> {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            self.writes += 1;
            if !self.cleanup_done.get() {
                self.writes_before_cleanup += 1;
            }
            Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
        }
    }

    #[test]
    fn a_closed_diagnostic_stream_cannot_skip_cleanup() {
        for stop in [Stop::Signalled(libc::SIGINT), Stop::TimedOut] {
            let cleanup_done = std::cell::Cell::new(false);
            let mut closed = ClosedStream {
                cleanup_done: &cleanup_done,
                writes_before_cleanup: 0,
                writes: 0,
            };
            let failed = report_stop(
                stop,
                || {
                    cleanup_done.set(true);
                    vec!["cleanup failed, programs may still be running: stub".to_string()]
                },
                &mut closed,
            );
            assert!(cleanup_done.get(), "cleanup did not run for {stop:?}");
            assert!(failed, "the cleanup failure was lost for {stop:?}");
            assert!(closed.writes > 0, "nothing was reported for {stop:?}");
            assert_eq!(
                closed.writes_before_cleanup, 0,
                "output came before cleanup"
            );
        }
        let mut text = Vec::new();
        assert!(!report_stop(Stop::Signalled(2), Vec::new, &mut text));
        assert_eq!(
            String::from_utf8(text).unwrap(),
            "received signal 2; stopped the environment\n"
        );
    }

    fn mark(identity: (u64, u64), contents: &str) -> LogMark {
        let bytes = contents.as_bytes();
        let tail_start = bytes.len().saturating_sub(LOG_MARK_TAIL as usize);
        LogMark {
            identity,
            len: bytes.len() as u64,
            tail: bytes[tail_start..].to_vec(),
        }
    }

    #[test]
    fn the_trace_summary_covers_only_what_this_run_appended() {
        let file = (1, 100);
        let earlier = "{\"event\":\"unimpl_api\",\"detail\":\"old.dll!Earlier\"}\n";
        let this_run = "{\"event\":\"unimpl_api\",\"detail\":\"new.dll!ThisRun\"}\n";
        let log = format!("{earlier}{this_run}");
        let before = mark(file, earlier);
        let fresh = appended_since(log.as_bytes(), file, Some(&before));
        assert_eq!(fresh, this_run.as_bytes());
        let rendered = render_trace(&String::from_utf8_lossy(fresh));
        assert!(rendered.contains("new.dll!ThisRun"), "{rendered}");
        assert!(!rendered.contains("old.dll!Earlier"), "{rendered}");
        // Nothing appended: nothing to summarize.
        assert!(appended_since(earlier.as_bytes(), file, Some(&before)).is_empty());
        // No log before the run: everything in it is from this run.
        assert_eq!(
            appended_since(this_run.as_bytes(), file, None),
            this_run.as_bytes()
        );
    }

    #[test]
    fn a_replaced_log_is_summarized_in_full_whatever_its_size() {
        let old_file = (1, 100);
        let new_file = (1, 200);
        let old = "{\"event\":\"unimpl_api\",\"detail\":\"old.dll!Earlier\"}\n";
        let before = mark(old_file, old);
        let record = "{\"event\":\"unimpl_api\",\"detail\":\"new.dll!A\"}\n";
        // Shorter, exactly as long, and longer than the old log: the old length must never be
        // used as an offset into a different file.
        let shorter = &record[..record.len() - 1];
        let same_size = format!("{:<width$}\n", record.trim_end(), width = old.len() - 1);
        let longer = format!("{record}{record}{record}");
        assert!(shorter.len() < old.len() && same_size.len() == old.len());
        assert!(longer.len() > old.len());
        for replacement in [shorter, same_size.as_str(), longer.as_str()] {
            let fresh = appended_since(replacement.as_bytes(), new_file, Some(&before));
            assert_eq!(fresh, replacement.as_bytes(), "{} bytes", replacement.len());
        }
        // Rewritten in place (same file, different contents before the old end).
        let fresh = appended_since(longer.as_bytes(), old_file, Some(&before));
        assert_eq!(fresh, longer.as_bytes());
        assert_eq!(
            summarize_jsonl(&String::from_utf8_lossy(fresh)).total_lines,
            3
        );
    }

    #[test]
    fn a_different_file_is_new_in_full_even_when_it_starts_with_the_old_bytes() {
        // Only the file identity can tell these apart: the replacement begins with exactly the
        // old log's bytes and then has more, so the bytes before the old end still match.
        let old = "{\"event\":\"unimpl_api\",\"detail\":\"old.dll!Earlier\"}\n";
        let more = "{\"event\":\"unimpl_api\",\"detail\":\"new.dll!ThisRun\"}\n";
        let replacement = format!("{old}{more}");
        let before = mark((1, 100), old);
        let fresh = appended_since(replacement.as_bytes(), (1, 200), Some(&before));
        assert_eq!(fresh, replacement.as_bytes());
        // Control: the same bytes in the same file are an append, and only the rest is new.
        let appended = appended_since(replacement.as_bytes(), (1, 100), Some(&before));
        assert_eq!(appended, more.as_bytes());
    }

    #[test]
    fn a_log_path_that_is_not_a_regular_file_never_blocks_the_run() {
        let dir = env::temp_dir().join(format!("bx-cli-lognonfile-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("trace.fifo");
        let made = Command::new("/usr/bin/mkfifo").arg(&fifo).status().unwrap();
        assert!(made.success());
        // A FIFO with no writer: a plain open for reading would wait here forever.
        let (tx, rx) = std::sync::mpsc::channel();
        let probe = fifo.clone();
        std::thread::spawn(move || {
            let _ = tx.send((log_mark(&probe), read_log(&probe)));
        });
        let (mark_of_fifo, contents_of_fifo) = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("reading a FIFO log path blocked");
        assert_eq!(mark_of_fifo, None);
        assert_eq!(contents_of_fifo, None);
        // A directory and a missing path are not logs either; a regular file still is.
        assert_eq!(log_mark(&dir), None);
        assert_eq!(read_log(&dir), None);
        assert_eq!(log_mark(&dir.join("absent")), None);
        let real = dir.join("trace.jsonl");
        fs::write(&real, "{}\n").unwrap();
        assert_eq!(log_mark(&real).map(|m| m.len), Some(3));
        assert_eq!(
            read_log(&real).map(|(_, bytes)| bytes),
            Some(b"{}\n".to_vec())
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn log_marks_follow_the_file_on_disk() {
        let dir = env::temp_dir().join(format!("bx-cli-logmark-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let log = dir.join("trace.jsonl");
        assert_eq!(log_mark(&log), None);
        let old = "{\"event\":\"unimpl_api\",\"detail\":\"old.dll!Earlier\"}\n";
        fs::write(&log, old).unwrap();
        let before = log_mark(&log).unwrap();
        assert_eq!(before.len, old.len() as u64);
        assert_eq!(before.tail, old.as_bytes());

        // Appended to, as bx_runtime_veh does: only the new record is this run's.
        let added = "{\"event\":\"unimpl_api\",\"detail\":\"new.dll!ThisRun\"}\n";
        fs::write(&log, format!("{old}{added}")).unwrap();
        let (identity, bytes) = read_log(&log).unwrap();
        assert_eq!(
            appended_since(&bytes, identity, Some(&before)),
            added.as_bytes()
        );

        // Replaced by a new, longer file during the run: all of it is this run's.
        let replacement = dir.join("replacement");
        let longer = format!("{added}{added}{added}");
        fs::write(&replacement, &longer).unwrap();
        fs::rename(&replacement, &log).unwrap();
        let (identity, bytes) = read_log(&log).unwrap();
        assert_ne!(identity, before.identity);
        let fresh = appended_since(&bytes, identity, Some(&before));
        assert_eq!(
            summarize_jsonl(&String::from_utf8_lossy(fresh)).total_lines,
            3
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_pause_in_an_earlier_phase_is_not_charged_to_the_guest() {
        let limit = Some(Duration::from_secs(2));
        let ms = Duration::from_millis;
        // As reviewed: paused 2.5 s during wineboot with --timeout 2, 0.3 s actually running.
        assert_eq!(
            guest_time_left(limit, active_time(ms(2800), ms(2500))),
            Ok(Some(ms(1700)))
        );
        // Without a pause the wall clock counts in full.
        assert_eq!(
            guest_time_left(limit, active_time(ms(500), Duration::ZERO)),
            Ok(Some(ms(1500)))
        );
        // Initialization that really ran for the whole timeout still stops the launch.
        assert!(guest_time_left(limit, active_time(ms(5000), ms(2500))).is_err());
        // More suspension than elapsed time cannot go negative.
        assert_eq!(active_time(ms(100), ms(900)), Duration::ZERO);
    }

    #[test]
    fn staging_into_a_prefix_the_bottle_did_not_launch_in_is_reported() {
        let resolved_before = Path::new("/bottles/managed/corp");
        let stub = PathBuf::from("/bottles/private/corp");
        // CrossOver created a private stub during launch: the bottle now resolves there.
        let moved = staging_prefix_mismatch(resolved_before, Some("corp"), |name| {
            assert_eq!(name, "corp");
            Ok(stub.clone())
        });
        assert_eq!(moved, Ok(Some(stub)));
        // The usual case: the bottle still resolves to where the shims went.
        let same = staging_prefix_mismatch(resolved_before, Some("corp"), |_| {
            Ok(resolved_before.to_path_buf())
        });
        assert_eq!(same, Ok(None));
        // A bare --prefix is launched exactly where it was staged; nothing is re-resolved.
        let bare = staging_prefix_mismatch(resolved_before, None, |_| {
            panic!("a bare prefix must not be re-resolved")
        });
        assert_eq!(bare, Ok(None));
        // A resolver failure is passed on, not mistaken for a match.
        let failed = staging_prefix_mismatch(resolved_before, Some("corp"), |_| {
            Err("cannot locate".to_string())
        });
        assert_eq!(failed, Err("cannot locate".to_string()));
    }

    #[test]
    fn the_guest_is_not_started_when_initialization_used_the_whole_timeout() {
        let limit = Some(Duration::from_secs(30));
        assert_eq!(guest_time_left(None, Duration::from_secs(999)), Ok(None));
        assert_eq!(
            guest_time_left(limit, Duration::from_secs(12)),
            Ok(Some(Duration::from_secs(18)))
        );
        for used in [Duration::from_secs(30), Duration::from_secs(45)] {
            let err = guest_time_left(limit, used).unwrap_err();
            assert!(err.contains("initialization"), "{err}");
            assert!(err.contains("guest was not started"), "{err}");
        }
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_run_arguments() {
        for bare in [&["--prefix", "/tmp/p"][..], &[]] {
            let mut list = args(&["--exe", "a.exe", "--backend", "d3dmetal"]);
            list.extend(args(bare));
            let error = parse_run_args(&list).unwrap_err();
            assert!(error.contains("--backend needs --bottle"), "{error}");
        }
        let run = parse_run_args(&args(&[
            "--exe",
            "a.exe",
            "--bottle",
            "b",
            "--timeout",
            "30",
            "--backend",
            "d3dmetal",
        ]))
        .unwrap();
        assert_eq!(run.timeout, Some(Duration::from_secs(30)));
        assert_eq!(run.backend.as_deref(), Some("d3dmetal"));
        assert_eq!(run.shims_dir, PathBuf::from("build-shims/bin"));
        assert_eq!(run.profile, "lockhart");
        let plain = parse_run_args(&args(&["--exe", "a.exe"])).unwrap();
        assert!(plain.timeout.is_none() && plain.bottle.is_none() && plain.prefix.is_none());
        for bad in [
            &["--exe", "a.exe", "--timeout", "0"][..],
            &["--exe", "a.exe", "--timeout", "soon"],
            &["--exe", "a.exe", "--backend", "dmxt2"],
            &["--exe", "a.exe", "--bottle", "../x"],
            &["--exe", "a.exe", "--timeout"],
            &["--bottle", "b"],
        ] {
            assert!(parse_run_args(&args(bad)).is_err(), "{bad:?}");
        }
    }

    // A stub CXBottle stands in for CrossOver's: this checks the lookup's environment and that
    // a timeout's cleanup is aimed at the prefix it returns, not at the default directory.
    #[test]
    fn a_timeout_cleans_up_a_bottle_outside_the_default_directory() {
        use std::os::unix::fs::PermissionsExt;
        let root = env::temp_dir().join(format!("bx-cli-altbottle-{}", std::process::id()));
        let bottle = root.join("elsewhere/mine");
        fs::create_dir_all(&bottle).unwrap();
        fs::create_dir_all(root.join("cx/lib/perl")).unwrap();
        fs::write(
            root.join("cx/lib/perl/CXBottle.pm"),
            r#"package CXBottle;
sub get_crossover_config {}
sub setup_bottle_wineprefix {
    my $p = "$ENV{CX_BOTTLE_PATH}/$ENV{CX_BOTTLE}";
    return (undef, undef) unless -d $p;
    $ENV{WINEPREFIX} = $p;
    return ('private', $p);
}
1;
"#,
        )
        .unwrap();
        let query = |name: &str| {
            let mut command = Command::new("/usr/bin/perl");
            command.env("CX_BOTTLE_PATH", root.join("elsewhere"));
            resolve_bottle_prefix(&root.join("cx"), command, name)
        };
        assert!(query("absent").is_err());
        let prefix = query("mine").unwrap();
        assert_eq!(prefix, bottle);

        let server = root.join("wineserver");
        let seen = root.join("seen");
        fs::write(
            &server,
            format!(
                "#!/bin/sh\necho \"$1 $WINEPREFIX\" >> '{}'\n",
                seen.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&server, fs::Permissions::from_mode(0o755)).unwrap();
        let mut sleeper = Command::new("/bin/sh");
        sleeper.args(["-c", "sleep 30"]);
        let outcome =
            supervise::supervise(sleeper, Some(Duration::from_millis(200)), || 0).unwrap();
        assert!(matches!(outcome, Outcome::Stopped(Stop::TimedOut)));
        supervise::stop_server(&server, &prefix, &[]).unwrap();
        let expected = format!("-k {0}\n-w {0}\n", bottle.display());
        assert_eq!(fs::read_to_string(&seen).unwrap(), expected);
        fs::remove_dir_all(root).unwrap();
    }

    // Regression test starting with only a managed bottle and no private stub: the launch creates
    // the private stub, and timeout cleanup re-resolves via CXBottle so wineserver stops the stub.
    #[test]
    fn a_timeout_cleans_up_a_managed_bottle_private_stub_created_on_first_launch() {
        use std::os::unix::fs::PermissionsExt;
        let root = env::temp_dir().join(format!("bx-cli-managed-stub-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let managed = root.join("managed/corp");
        let private_dir = root.join("private");
        let private_stub = private_dir.join("corp");
        fs::create_dir_all(&managed).unwrap();
        fs::create_dir_all(&private_dir).unwrap();
        fs::create_dir_all(root.join("cx/lib/perl")).unwrap();
        fs::write(
            root.join("cx/lib/perl/CXBottle.pm"),
            r#"package CXBottle;
sub get_crossover_config {}
sub setup_bottle_wineprefix {
    my $priv = "$ENV{CX_BOTTLE_PATH}/$ENV{CX_BOTTLE}";
    if (-f "$priv/system.reg") {
        $ENV{WINEPREFIX} = $priv;
        return ('private', $priv);
    }
    my $mgmt = "$ENV{CX_MANAGED_BOTTLE_PATH}/$ENV{CX_BOTTLE}";
    if (-d $mgmt) {
        $ENV{WINEPREFIX} = $mgmt;
        return ('managed', $mgmt);
    }
    return (undef, undef);
}
1;
"#,
        )
        .unwrap();

        let query = |name: &str| {
            let mut command = Command::new("/usr/bin/perl");
            command
                .env("CX_BOTTLE_PATH", &private_dir)
                .env("CX_MANAGED_BOTTLE_PATH", root.join("managed"));
            resolve_bottle_prefix(&root.join("cx"), command, name)
        };

        // Before launch there is no private stub, so CXBottle reports the managed bottle.
        assert!(!private_stub.exists());
        let initial = query("corp").unwrap();
        assert_eq!(initial, managed);

        // Simulated first launch creates the private stub before hanging until timeout.
        let mut launcher = Command::new("/bin/sh");
        launcher.args([
            "-c",
            &format!(
                "mkdir -p '{0}' && touch '{0}/system.reg' && exec sleep 30",
                private_stub.display()
            ),
        ]);
        let outcome =
            supervise::supervise(launcher, Some(Duration::from_millis(300)), || 0).unwrap();
        assert!(matches!(outcome, Outcome::Stopped(Stop::TimedOut)));

        let prefixes = cleanup_prefixes_for_stop(&initial, Some("corp"), query).unwrap();
        assert_eq!(prefixes, vec![private_stub.clone(), managed.clone()]);

        let server = root.join("wineserver");
        let seen = root.join("seen");
        fs::write(
            &server,
            format!(
                "#!/bin/sh\necho \"$1 $WINEPREFIX\" >> '{}'\n",
                seen.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&server, fs::Permissions::from_mode(0o755)).unwrap();
        for prefix in &prefixes {
            supervise::stop_server(&server, prefix, &[]).unwrap();
        }
        let expected = format!(
            "-k {0}\n-w {0}\n-k {1}\n-w {1}\n",
            private_stub.display(),
            managed.display()
        );
        assert_eq!(fs::read_to_string(&seen).unwrap(), expected);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn xaudio2_9_is_overridden_to_native() {
        // Wine's built-in xaudio2_9 wins over a native shim of the same name even when the
        // native file sits beside the executable; measured on CrossOver 26.3, where the
        // fixture loaded Wine's mfplat-backed engine until this override was added.
        assert!(
            SHIM_DLL_OVERRIDES
                .split(',')
                .any(|entry| entry.eq_ignore_ascii_case("xaudio2_9")),
            "SHIM_DLL_OVERRIDES must name xaudio2_9"
        );
    }

    #[test]
    fn bottle_mode_passes_overrides_and_backend_as_launcher_options() {
        assert_eq!(bottle_options(None), ["--dll", SHIM_DLL_OVERRIDES]);
        assert_eq!(
            bottle_options(Some("dxvk"))[2..],
            ["--env", "CX_GRAPHICS_BACKEND=dxvk"]
        );
    }

    #[test]
    fn isolated_env_strips_secrets_and_pins_path() {
        let host = BTreeMap::from([
            ("HOME", "/Users/tester"),
            ("USER", "tester"),
            ("PATH", "/custom/dev/bin:/usr/bin"),
            ("GH_TOKEN", "secret_token"),
            ("AWS_SECRET_ACCESS_KEY", "secret_aws"),
            ("CX_GRAPHICS_BACKEND", "wined3d"),
        ]);
        let child = collect_isolated_host_env(|k| host.get(k).map(|s| (*s).to_string()));
        assert_eq!(child.get("PATH").map(String::as_str), Some(SAFE_CHILD_PATH));
        assert_eq!(child.get("HOME").map(String::as_str), Some("/Users/tester"));
        assert_eq!(child.get("USER").map(String::as_str), Some("tester"));
        assert!(!child.contains_key("GH_TOKEN"));
        assert!(!child.contains_key("AWS_SECRET_ACCESS_KEY"));
        assert!(!child.contains_key("CX_GRAPHICS_BACKEND"));
    }

    #[test]
    fn isolated_env_passes_only_the_named_veh_diagnostics() {
        let host = BTreeMap::from([
            ("BX_VEH_AV_CONTEXT", "1"),
            ("BX_VEH_SAMPLE", "5"),
            ("BX_VEH_UNKNOWN", "x"),
            ("BX_LOG_FILE", "/tmp/elsewhere.jsonl"),
            ("GH_TOKEN", "secret_token"),
        ]);
        let child = collect_isolated_host_env(|k| host.get(k).map(|s| (*s).to_string()));
        assert_eq!(
            child.get("BX_VEH_AV_CONTEXT").map(String::as_str),
            Some("1")
        );
        assert_eq!(child.get("BX_VEH_SAMPLE").map(String::as_str), Some("5"));
        assert!(!child.contains_key("BX_VEH_UNKNOWN"));
        assert!(!child.contains_key("BX_LOG_FILE"));
        assert!(!child.contains_key("GH_TOKEN"));
    }

    /// Every diagnostic switch the shims read must survive the isolated child
    /// environment, or the switch is unreachable through the sanctioned runner
    /// (the reviewer of #121 measured `BX_DSTORAGE_TRACE=1` being stripped, so
    /// the probe gating looked like "the probes are gone" either way).
    #[test]
    fn isolated_env_passes_the_diagnostic_switches_the_shims_read() {
        let names = [
            "BX_LOG_LEVEL",
            "BX_CONSOLE_SHADERS",
            "BX_DSTORAGE_TRACE",
            "BX_SOAK_SECONDS",
        ];
        let host: BTreeMap<&str, &str> = names.iter().map(|n| (*n, "1")).collect();
        let child = collect_isolated_host_env(|k| host.get(k).map(|s| (*s).to_string()));
        for name in names {
            assert_eq!(
                child.get(name).map(String::as_str),
                Some("1"),
                "{name} must reach the guest"
            );
        }
    }

    #[test]
    fn converts_unix_path_to_wine_z_drive() {
        assert_eq!(
            unix_to_wine_z_path(Path::new("/tmp/bx-test.jsonl")),
            "Z:\\tmp\\bx-test.jsonl"
        );
    }

    #[test]
    fn formats_amd_trap_summary_lines() {
        let sampled = TrapCount {
            events: 3,
            lower_bound: Some(4),
        };
        assert_eq!(
            format_amd_trap_line("clzero", &sampled),
            "clzero VEH traps   : at least 4 (sampled)"
        );
        assert_eq!(
            format_amd_trap_line("monitorx", &sampled),
            "monitorx VEH traps : at least 4 (sampled)"
        );
        let unnumbered = TrapCount {
            events: 2,
            lower_bound: None,
        };
        assert_eq!(
            format_amd_trap_line("rdpru", &unnumbered),
            "rdpru VEH traps    : 2 samples"
        );
    }

    #[test]
    fn formats_clwb_summary_lines() {
        assert_eq!(format_clwb_line(0, None), "clwb VEH traps     : 0");
        assert_eq!(format_clwb_line(2, None), "clwb VEH samples   : 2");
        assert_eq!(
            format_clwb_line(3, Some(4)),
            "clwb VEH traps     : at least 4 (sampled)"
        );
    }

    /// Wrap a raw LLVM bitcode stream in the `DXBC` + `DXIL` program header
    /// that `bx-cli shader` reads.
    fn container_with_bitcode(bitcode: &[u8]) -> Vec<u8> {
        const PREFIX: usize = 8;
        const BITCODE_HEADER: usize = 16;
        let bitcode_off = BITCODE_HEADER;
        let bitcode_size = bitcode.len();
        let mut program_bytes = PREFIX + bitcode_off + bitcode_size;
        let pad = (4 - program_bytes % 4) % 4;
        program_bytes += pad;

        let mut header = vec![0u8; PREFIX + BITCODE_HEADER];
        header[0..4].copy_from_slice(&1u32.to_le_bytes()); // programVersion
        header[4..8].copy_from_slice(&((program_bytes / 4) as u32).to_le_bytes());
        header[8..12].copy_from_slice(b"DXIL");
        header[12..16].copy_from_slice(&1u32.to_le_bytes()); // dxil version
        header[16..20].copy_from_slice(&(bitcode_off as u32).to_le_bytes());
        header[20..24].copy_from_slice(&(bitcode_size as u32).to_le_bytes());

        let mut payload = header;
        payload.extend_from_slice(bitcode);
        payload.extend(std::iter::repeat_n(0u8, pad));

        let total = 32 + 4 + 8 + payload.len();
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(b"DXBC");
        out.extend_from_slice(&[0u8; 16]);
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&(total as u32).to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes()); // chunk count
        out.extend_from_slice(&36u32.to_le_bytes()); // offset table entry
        out.extend_from_slice(b"DXIL");
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&payload);
        out
    }

    #[test]
    fn a_container_with_64_bit_atomics_names_the_operations() {
        // `atomic64_buffer.hlsl` uses `InterlockedAdd64` then
        // `InterlockedMax64` on a `RWByteAddressBuffer` (`uint64_t`), which
        // the compiler encodes as atomicOp 0 then 7: `Add` then `UMax`.
        let bitcode = include_bytes!(
            "../../../../shader-transpiler/crates/dxbc-accc/tests/fixtures/dxc_atomic64_buffer.bc"
        );
        let container = container_with_bitcode(bitcode);
        let report = dxbc_accc::dxil_bitcode::inspect_bitcode_report(
            dxbc_accc::dxil_bitcode_bytes(&container).unwrap().unwrap(),
        )
        .unwrap();
        assert_eq!(
            report.support,
            dxbc_accc::dxil_bitcode::Atomic64Support::Present
        );
        let names: Vec<&str> = report.ops.iter().map(|op| op.hlsl_name()).collect();
        assert_eq!(names, vec!["InterlockedAdd", "InterlockedUMax"]);
    }

    #[test]
    fn a_container_without_64_bit_atomics_reports_absent() {
        let bitcode =
            include_bytes!("../../../../shader-transpiler/crates/dxbc-accc/tests/fixtures/none.bc");
        let report = dxbc_accc::dxil_bitcode::inspect_bitcode_report(
            dxbc_accc::dxil_bitcode_bytes(&container_with_bitcode(bitcode))
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            report.support,
            dxbc_accc::dxil_bitcode::Atomic64Support::Absent
        );
        assert!(report.ops.is_empty());
    }

    #[test]
    fn a_log_without_shader_gate_records_renders_as_before() {
        let log = r#"{"ts_ms":10,"tid":1,"level":"INFO","sub":"runtime_veh","event":"clwb_trapped","detail":"rip=0x1000 len=4 total_traps=1"}
{"ts_ms":12,"tid":1,"level":"WARN","sub":"stub","event":"unimpl_api","detail":"d3d12_xs.dll!D3D12XboxCreateDevice"}
{"ts_ms":16,"tid":1,"level":"WARN","sub":"com_vtable","event":"unimpl_vtable","detail":"ID3D12Device11[44]::CreatePlacedResourceX"}
"#;
        let rendered = render_trace(log);
        assert!(!rendered.contains("Shader"), "{rendered}");
        assert!(!rendered.contains("shader_gate"), "{rendered}");
        assert_eq!(
            rendered,
            "Trace events       : 3\n\
             clwb VEH traps     : at least 1 (sampled)\n\
             ADX illegal ops    : 0\n\
             \n\
             Unimplemented APIs:\n\
             \x20     1x  d3d12_xs.dll!D3D12XboxCreateDevice\n\
             \n\
             Unimplemented COM vtable slots:\n\
             \x20     1x  ID3D12Device11[44]::CreatePlacedResourceX\n"
        );
        assert_eq!(format_shader_gate_section(&summarize_jsonl(log)), "");
    }

    #[test]
    fn renders_breakpoint_exceptions_with_module_and_rva() {
        let log = r#"{"ts_ms":5,"tid":7,"level":"WARN","sub":"runtime_veh","event":"breakpoint_exception","exception_code":"0x80000003","module":"title.exe","module_base":"0x0000000140000000","rva":"0x0000000002236178","address":"0x0000000142236178","record":1,"limit":16}
"#;
        let rendered = render_trace(log);
        assert!(
            rendered.contains(
                "\nBreakpoint/assert exceptions, first chance (1):\n  code=0x80000003 \
                 title.exe + RVA=0x0000000002236178 (module_base=0x0000000140000000 \
                 address=0x0000000142236178)\n"
            ),
            "{rendered}"
        );
        assert!(!rendered.contains("Unhandled exceptions"), "{rendered}");
        assert!(
            !rendered.contains("cap of"),
            "one of 16 records is not the cap: {rendered}"
        );
    }

    #[test]
    fn notes_when_the_breakpoint_record_cap_is_reached() {
        let log = r#"{"ts_ms":5,"tid":7,"level":"WARN","sub":"runtime_veh","event":"breakpoint_exception","exception_code":"0x80000003","module":"title.exe","module_base":"0x0000000140000000","rva":"0x10","address":"0x0000000140000010","record":15,"limit":16}
{"ts_ms":6,"tid":7,"level":"WARN","sub":"runtime_veh","event":"breakpoint_exception","exception_code":"0x80000003","module":"title.exe","module_base":"0x0000000140000000","rva":"0x10","address":"0x0000000140000010","record":16,"limit":16}
"#;
        let rendered = render_trace(log);
        assert!(
            rendered.contains("  cap of 16 records reached; later breakpoints were not recorded\n"),
            "{rendered}"
        );
    }

    #[test]
    fn notes_the_cap_when_a_capped_record_is_not_the_last_line() {
        // Two threads (or processes) appending: the capped record lands before record 15.
        let log = r#"{"ts_ms":5,"tid":7,"level":"WARN","sub":"runtime_veh","event":"breakpoint_exception","exception_code":"0x80000003","module":"title.exe","module_base":"0x0000000140000000","rva":"0x10","address":"0x0000000140000010","record":16,"limit":16}
{"ts_ms":6,"tid":8,"level":"WARN","sub":"runtime_veh","event":"breakpoint_exception","exception_code":"0x80000003","module":"title.exe","module_base":"0x0000000140000000","rva":"0x10","address":"0x0000000140000010","record":15,"limit":16}
"#;
        let rendered = render_trace(log);
        assert!(
            rendered.contains("  cap of 16 records reached; later breakpoints were not recorded\n"),
            "{rendered}"
        );
    }

    #[test]
    fn prints_the_address_of_a_breakpoint_outside_any_image() {
        let log = r#"{"ts_ms":6,"tid":7,"level":"WARN","sub":"runtime_veh","event":"breakpoint_exception","exception_code":"0xc0000420","module":"?","module_base":"0x0000000000000000","rva":"0x0000000000000000","address":"0x0000000000410000","record":2,"limit":16}
"#;
        let rendered = render_trace(log);
        assert!(
            rendered.contains("address=0x0000000000410000"),
            "{rendered}"
        );
    }

    #[test]
    fn renders_decisions_kinds_stages_gaps_and_missing_bridge() {
        // Realistic records, matching the emitter in shims/d3d12_xs/shader_gate.cpp.
        let log = r#"{"ts_ms":10,"tid":1,"level":"INFO","sub":"d3d12_xs","event":"shader_gate","detail":"pso=compute stage=CS decision=pass_dxil hr=0x00000000 kind=dxil shader_stage=5 sm=6.6 bytes=1234 dxil=800 accc=0 sfi0=0x4000 wave_ops=1 int64_ops=0 atomic64=typed, wave_lanes=64-64"}
{"ts_ms":12,"tid":1,"level":"WARN","sub":"d3d12_xs","event":"shader_gate","detail":"pso=graphics stage=VS decision=reject_accc_only hr=0x80004001 kind=accc_only shader_stage=0 sm=6.0 bytes=2048 dxil=0 accc=512 sfi0=0x0 wave_ops=0 int64_ops=0 atomic64= wave_lanes=none"}
{"ts_ms":16,"tid":1,"level":"WARN","sub":"d3d12_xs","event":"shader_d3dmetal_gap","detail":"pso=compute stage=CS wave_lanes_min=64 atomic64_flags=0x400000: D3DMetal creates such pipelines but does not run them (#453)"}
{"ts_ms":18,"tid":1,"level":"WARN","sub":"d3d12_xs","event":"shader_bridge_missing","detail":"bx_shader_bridge.dll not found beside d3d12_xs.dll; shaders pass unclassified, ACCC-only refused"}
"#;
        let rendered = render_trace(log);
        assert!(rendered.contains("Shader gate:"), "{rendered}");
        assert!(rendered.contains("shader_gate records : 2"), "{rendered}");
        assert!(rendered.contains("decisions:"), "{rendered}");
        assert!(rendered.contains("    1x  pass_dxil"), "{rendered}");
        assert!(rendered.contains("    1x  reject_accc_only"), "{rendered}");
        assert!(rendered.contains("kinds:"), "{rendered}");
        assert!(rendered.contains("    1x  dxil"), "{rendered}");
        assert!(rendered.contains("    1x  accc_only"), "{rendered}");
        assert!(rendered.contains("stages:"), "{rendered}");
        assert!(rendered.contains("    1x  CS"), "{rendered}");
        assert!(rendered.contains("    1x  VS"), "{rendered}");
        assert!(rendered.contains("D3DMetal gaps (1):"), "{rendered}");
        assert!(
            rendered.contains("  pso=compute stage=CS wave_lanes_min=64 atomic64_flags=0x400000"),
            "{rendered}"
        );
        assert!(
            rendered.contains("Shader bridge missing (1):"),
            "{rendered}"
        );
        assert!(
            rendered.contains("bx_shader_bridge.dll not found beside d3d12_xs.dll"),
            "{rendered}"
        );
        // #497 review point 5: name the rejected pipeline and its HRESULT, not just a count.
        assert!(
            rendered.contains("Non-pass pipeline decisions (1):"),
            "{rendered}"
        );
        assert!(
            rendered.contains("pso=graphics stage=VS decision=reject_accc_only hr=0x80004001"),
            "{rendered}"
        );
        assert!(!rendered.contains("decision=pass_dxil hr="), "{rendered}");
        assert!(!rendered.contains("unparsed"), "{rendered}");
    }

    #[test]
    fn an_unparsable_shader_gate_detail_shows_the_unparsed_count() {
        let log = r#"{"ts_ms":20,"tid":1,"level":"INFO","sub":"d3d12_xs","event":"shader_gate","detail":"garbage"}
{"ts_ms":22,"tid":1,"level":"INFO","sub":"d3d12_xs","event":"shader_gate","detail":"pso=compute stage=CS decision=pass_dxil hr=0x00000000 kind=dxil shader_stage=5 sm=6.6 bytes=100 dxil=64 accc=0 sfi0=0x0 wave_ops=0 int64_ops=0 atomic64= wave_lanes=0-4294967295"}
"#;
        let rendered = render_trace(log);
        assert!(rendered.contains("shader_gate records : 2"), "{rendered}");
        assert!(rendered.contains("unparsed details    : 1"), "{rendered}");
        assert!(rendered.contains("    1x  pass_dxil"), "{rendered}");
    }

    /// The usage paths must not be inverted: an explicit `--help` succeeded,
    /// a bare invocation did nothing, and an unknown subcommand is an error.
    #[test]
    fn help_succeeds_on_stdout_and_a_bare_invocation_is_a_usage_error() {
        for flag in ["--help", "-h", "help"] {
            let argv = args(&[flag]);
            let dispatch = Dispatch::classify(&argv);
            assert_eq!(
                dispatch,
                Dispatch::Help,
                "{flag} is an explicit help request"
            );
            assert!(dispatch.usage_on_stdout(), "{flag} prints usage on stdout");
            assert!(!dispatch.is_usage_error(), "{flag} must exit 0");
        }

        let empty: Vec<String> = Vec::new();
        let none = Dispatch::classify(&empty);
        assert_eq!(none, Dispatch::NoArgs);
        assert!(!none.usage_on_stdout(), "a bare invocation writes stderr");
        assert!(
            none.is_usage_error(),
            "a bare invocation did nothing, so it must not report success"
        );

        let bogus_argv = args(&["definitely-not-a-subcommand"]);
        let bogus = Dispatch::classify(&bogus_argv);
        assert_eq!(bogus, Dispatch::Unknown("definitely-not-a-subcommand"));
        assert!(
            !bogus.usage_on_stdout(),
            "an unknown subcommand writes stderr"
        );
        assert!(bogus.is_usage_error(), "an unknown subcommand is an error");

        for real in [
            "doctor",
            "probe",
            "shader",
            "setup",
            "preflight",
            "trace",
            "run",
        ] {
            let argv = args(&[real]);
            let dispatch = Dispatch::classify(&argv);
            assert_eq!(dispatch, Dispatch::Sub(real), "{real} is a real subcommand");
            assert!(!dispatch.usage_on_stdout(), "{real} prints no usage");
            assert!(!dispatch.is_usage_error(), "{real} is not a usage error");
        }
    }

    /// Every subcommand the usage text advertises must be dispatchable, and the two
    /// `shader` sub-subcommands must be recognised on `args[1]` rather than being
    /// opened as a file named "translate"/"coverage".
    #[test]
    fn every_advertised_subcommand_is_dispatched() {
        let usage = usage_text();
        for advertised in [
            "doctor",
            "probe",
            "shader",
            "setup",
            "preflight",
            "trace",
            "run",
        ] {
            assert!(
                usage.contains(&format!("bx-cli {advertised}")),
                "{advertised} is dispatched but not advertised"
            );
        }
        // `shader translate` must not fall through to the blob-path handler: with no
        // arguments it has to print its own usage and fail, not try to read a file.
        let argv = args(&["shader", "translate"]);
        assert_eq!(Dispatch::classify(&argv), Dispatch::Sub("shader"));
        assert_eq!(cmd_shader_translate(&[]), ExitCode::FAILURE);
        // A path that is not a console container is refused with the decoder's reason.
        let bad = env::temp_dir().join(format!("bx-bad-container-{}.bin", std::process::id()));
        fs::write(&bad, b"not-a-container").unwrap();
        assert_eq!(
            cmd_shader_translate(&args(&[
                bad.to_str().unwrap(),
                bad.to_str().unwrap(),
                "--out",
                env::temp_dir().to_str().unwrap()
            ])),
            ExitCode::FAILURE
        );
        let _ = fs::remove_file(&bad);
        // An unknown translate option is still refused rather than ignored. (`--root` is a real
        // option now, so this uses one that is not.)
        assert_eq!(
            cmd_shader_translate(&args(&["--roots", "T,S:0:0"])),
            ExitCode::FAILURE
        );
        // ... and a --root layout the parser cannot read fails before any translation.
        assert_eq!(
            cmd_shader_translate(&args(&["--root", "Q:1"])),
            ExitCode::FAILURE
        );
    }

    /// The short form of a root layout: parameters in order, and `mem` for the memory form.
    #[test]
    fn root_layout_short_form_parses() {
        use gfx10_translate::RootKind;
        let layout = parse_root_layout("T,S:0:0,C2:1:0,B:2:3").expect("a valid layout");
        assert_eq!(layout.parameters.len(), 4);
        assert_eq!(layout.parameters[0].kind, RootKind::Table);
        assert_eq!(layout.parameters[1].kind, RootKind::Srv);
        assert_eq!(
            (layout.parameters[1].register, layout.parameters[1].space),
            (0, 0)
        );
        assert_eq!(layout.parameters[2].kind, RootKind::Constants);
        assert_eq!(layout.parameters[2].values, 2);
        assert_eq!(
            (layout.parameters[2].register, layout.parameters[2].space),
            (1, 0)
        );
        assert_eq!(layout.parameters[3].kind, RootKind::Cbv);
        assert_eq!(
            (layout.parameters[3].register, layout.parameters[3].space),
            (2, 3)
        );
        assert!(!layout.memory_based);

        let memory = parse_root_layout("T,mem").expect("a valid layout");
        assert_eq!(memory.parameters.len(), 1);
        assert!(memory.memory_based);

        // A bare register/space pair defaults to 0, as the ABI header's zero field does.
        let bare = parse_root_layout("U").expect("a valid layout");
        assert_eq!(
            (bare.parameters[0].register, bare.parameters[0].space),
            (0, 0)
        );

        for bad in ["", "Q", "T,", "C:1:0", "Cx:1:0", "T:1:0:0", "mem,mem2"] {
            assert!(parse_root_layout(bad).is_none(), "{bad} must not parse");
        }
    }

    /// Preflight: the target build and the GDK are required, and a missing one is named.
    #[test]
    fn preflight_requires_the_target_build_and_the_gdk() {
        let dir = env::temp_dir().join(format!("bx-preflight-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("a/b/include")).unwrap();

        // Target build: unset, missing, not a PE, a PE.
        assert!(check_target_exe(None).unwrap_err().contains("not set"));
        assert!(check_target_exe(Some("")).unwrap_err().contains("not set"));
        assert!(
            check_target_exe(None)
                .unwrap_err()
                .contains("bx-cli setup --find")
        );
        let missing = dir.join("none.exe");
        assert!(
            check_target_exe(missing.to_str())
                .unwrap_err()
                .contains("cannot be read")
        );
        let text = dir.join("text.exe");
        fs::write(&text, b"not a program").unwrap();
        assert!(
            check_target_exe(text.to_str())
                .unwrap_err()
                .contains("not name a Windows executable")
        );
        let pe = dir.join("title.exe");
        fs::write(&pe, b"MZ\x90\x00").unwrap();
        assert_eq!(check_target_exe(pe.to_str()), Ok("present".to_owned()));

        // GDK: unset, not a folder, a folder without the header, a folder with it nested.
        assert!(check_gdk_root(None).unwrap_err().contains("not set"));
        assert!(
            check_gdk_root(pe.to_str())
                .unwrap_err()
                .contains("not a folder")
        );
        assert!(
            check_gdk_root(dir.to_str())
                .unwrap_err()
                .contains("does not hold the GDK")
        );
        fs::write(dir.join("a/b/include").join(GDK_MARKER), b"// header").unwrap();
        assert!(check_gdk_root(dir.to_str()).unwrap().contains("found"));

        // Ghidra results: unset, not a results folder, results for another program, results
        // covering the target build (matched by its file name, whatever the case).
        assert!(check_ghidra_results(None).unwrap_err().contains("not set"));
        let results = dir.join("results");
        fs::create_dir_all(results.join("exports/other")).unwrap();
        assert!(
            check_ghidra_results(results.to_str())
                .unwrap_err()
                .contains("not a Ghidra results folder")
        );
        fs::create_dir_all(results.join("decompiled")).unwrap();
        fs::write(results.join(GHIDRA_REPORT), b"# RUN_REPORT").unwrap();
        fs::write(results.join("exports/other/functions.csv"), b"").unwrap();
        fs::write(
            results.join("exports/other/manifest.json"),
            br#"{"program": "other.dll", "rows": {}}"#,
        )
        .unwrap();
        assert!(check_ghidra_results(results.to_str()).is_ok());
        assert!(
            check_ghidra_for_target(results.to_str(), pe.to_str())
                .unwrap_err()
                .contains("do not cover")
        );
        assert!(
            check_ghidra_for_target(results.to_str(), None)
                .unwrap_err()
                .contains("target build is not set")
        );
        fs::create_dir_all(results.join("exports/t")).unwrap();
        fs::write(results.join("exports/t/functions.csv"), b"").unwrap();
        fs::write(
            results.join("exports/t/manifest.json"),
            br#"{"program":"TITLE.exe"}"#,
        )
        .unwrap();
        assert!(check_ghidra_for_target(results.to_str(), pe.to_str()).is_ok());

        // One missing requirement makes the whole preflight not ready, and says so.
        let (text, ready) = render_preflight(&[
            ("Target build", Ok("present".to_owned())),
            ("GDK", Err("not set".to_owned())),
        ]);
        assert!(!ready);
        assert!(text.contains("MISSING  GDK"), "{text}");
        assert!(text.contains("Fix what you can yourself"), "{text}");
        let (text, ready) = render_preflight(&[("Target build", Ok("present".to_owned()))]);
        assert!(ready && text.contains("Ready to work."), "{text}");

        assert!(
            free_gib(&dir).is_some(),
            "free space is measurable for an existing folder"
        );

        // Open-source DXC: unset, not a folder, folder without dxcompiler.dll, folder with valid PE32+ dxcompiler.dll.
        assert!(check_dxc_dir(None).unwrap_err().contains("not set"));
        assert!(
            check_dxc_dir(pe.to_str())
                .unwrap_err()
                .contains("not a folder")
        );
        let dxc_dir = dir.join("dxc");
        fs::create_dir_all(&dxc_dir).unwrap();
        assert!(
            check_dxc_dir(dxc_dir.to_str())
                .unwrap_err()
                .contains("no PC dxcompiler.dll")
        );
        let mut fake_dxc = vec![0u8; 0x200];
        fake_dxc[0..2].copy_from_slice(b"MZ");
        fake_dxc[0x3C..0x40].copy_from_slice(&0x40u32.to_le_bytes());
        fake_dxc[0x40..0x44].copy_from_slice(b"PE\0\0");
        fake_dxc[0x44..0x46].copy_from_slice(&0x8664u16.to_le_bytes());
        fake_dxc[0x54..0x56].copy_from_slice(&240u16.to_le_bytes());
        fake_dxc[0x58..0x5A].copy_from_slice(&0x020Bu16.to_le_bytes());
        fake_dxc[0x58 + 108..0x58 + 112].copy_from_slice(&16u32.to_le_bytes());
        fake_dxc.extend_from_slice(b"DxcCreateInstance\0");
        fs::write(dxc_dir.join("dxcompiler.dll"), &fake_dxc).unwrap();
        assert!(check_dxc_dir(dxc_dir.to_str()).unwrap().contains("found"));

        // Local settings: written, read back, unknown keys kept, comments ignored; the
        // environment variable wins over the saved value.
        let conf = dir.join("conf/local.conf");
        let mut values = BTreeMap::new();
        values.insert(TARGET_EXE_KEY.to_owned(), pe.to_string_lossy().into_owned());
        values.insert(
            DXC_DIR_KEY.to_owned(),
            dxc_dir.to_string_lossy().into_owned(),
        );
        values.insert("future_key".to_owned(), "kept".to_owned());
        write_local_config(&conf, &values).unwrap();
        let read = read_local_config(&conf);
        assert_eq!(read, values);
        assert_eq!(
            local_setting("BX_TEST_UNSET_VARIABLE_FOR_PREFLIGHT", DXC_DIR_KEY, &read).as_deref(),
            dxc_dir.to_str()
        );
        assert!(
            fs::read_to_string(&conf)
                .unwrap()
                .starts_with("# BetterXen local settings")
        );
        assert_eq!(read_local_config(&dir.join("absent.conf")), BTreeMap::new());
        assert_eq!(
            local_setting(
                "BX_TEST_UNSET_VARIABLE_FOR_PREFLIGHT",
                TARGET_EXE_KEY,
                &read
            )
            .as_deref(),
            pe.to_str()
        );
        assert_eq!(
            local_setting("BX_TEST_UNSET_VARIABLE_FOR_PREFLIGHT", GDK_ROOT_KEY, &read),
            None
        );
        assert_eq!(
            parse_local_config("# c\n\n a = 1 \nbroken line\nb=2=3\n").len(),
            2
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// `setup --find`: the GDK is recognised by its header and remembered as the first folder
    /// below Documents; build folders and hidden folders are not searched; a small executable
    /// is not taken for a title.
    #[test]
    fn find_recognises_the_gdk_and_skips_what_is_not_a_title() {
        let home = env::temp_dir().join(format!("bx-find-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        let header_dir = home.join("Documents/sdk/pkg/xbox/include/gen9");
        fs::create_dir_all(&header_dir).unwrap();
        fs::write(header_dir.join(GDK_MARKER), b"// header").unwrap();
        // The same header in places the search must not look.
        for skipped in [
            ".hidden/x",
            "Library/x",
            "Documents/proj/build-shims/x",
            "Documents/proj/target/x",
        ] {
            fs::create_dir_all(home.join(skipped)).unwrap();
            fs::write(home.join(skipped).join(GDK_MARKER), b"// header").unwrap();
        }
        // A small PE-looking file and a non-PE .exe: neither is a title.
        fs::create_dir_all(home.join("Documents/game")).unwrap();
        fs::write(home.join("Documents/game/small.exe"), b"MZ\x90\x00").unwrap();

        let found = search_for_materials(&home);
        assert_eq!(found.gdk_roots, vec![home.join("Documents/sdk")]);
        assert!(found.target_exes.is_empty());
        assert!(!found.truncated);

        assert_eq!(
            gdk_root_for(&home, &home.join("sdk2/include/d3d12_xs.h")),
            None,
            "a folder that does not exist is not a root"
        );
        fs::create_dir_all(home.join("sdk2/include")).unwrap();
        assert_eq!(
            gdk_root_for(&home, &home.join("sdk2/include/d3d12_xs.h")),
            Some(home.join("sdk2")),
            "directly below home, the first folder is the root"
        );
        assert!(!looks_like_title(&home.join("Documents/game/small.exe")));
        assert!(!looks_like_title(&home.join("Documents/game/absent.exe")));

        // Identical copies are one build, kept where the folder is fullest; a different file is
        // another build.
        let full = home.join("Documents/install");
        let stray = home.join("Downloads");
        fs::create_dir_all(&full).unwrap();
        fs::create_dir_all(&stray).unwrap();
        fs::write(full.join("title.exe"), b"same bytes").unwrap();
        fs::write(full.join("data1.pak"), b"x").unwrap();
        fs::write(full.join("data2.pak"), b"x").unwrap();
        fs::write(stray.join("title.exe"), b"same bytes").unwrap();
        fs::write(home.join("Documents/game/other.exe"), b"other bytes").unwrap();
        // Synthetic files are not PE images, so the folder is scored here by its entry count;
        // real candidates are scored by the imported DLLs found beside them.
        let entries = |path: &Path| {
            path.parent()
                .and_then(|dir| fs::read_dir(dir).ok())
                .map_or(0, Iterator::count)
        };
        let kept = distinct_builds_by(
            vec![
                stray.join("title.exe"),
                full.join("title.exe"),
                home.join("Documents/game/other.exe"),
            ],
            entries,
        );
        assert_eq!(
            companion_dlls(&full.join("title.exe")),
            0,
            "not a PE image: no companions"
        );
        assert_eq!(
            kept,
            vec![
                full.join("title.exe"),
                home.join("Documents/game/other.exe")
            ]
        );
        let _ = fs::remove_dir_all(&home);
    }

    /// The usage text must name every subcommand, so the classifier above is
    /// not testing a table that nothing prints.
    #[test]
    fn the_usage_text_names_every_subcommand() {
        let text = usage_text();
        assert!(
            text.contains("BetterXen Hybrid CLI"),
            "usage carries the banner"
        );
        for sub in ["doctor", "probe", "shader", "trace", "run"] {
            assert!(text.contains(sub), "usage documents {sub}");
        }
    }

    /// #590: the grouped view names each `(pso, stage)` pair with its count, wave width and
    /// 64-bit-atomic flags, in first-seen order, and says when a record lost its identity.
    #[test]
    fn renders_gaps_grouped_by_pipeline_and_stage() {
        let log = r#"{"event":"shader_d3dmetal_gap","detail":"pso=graphics stage=VS wave_lanes_min=64 atomic64_flags=0x0: D3DMetal creates such pipelines but does not run them (#453)"}
{"event":"shader_d3dmetal_gap","detail":"pso=compute stage=CS wave_lanes_min=64 atomic64_flags=0x400000: D3DMetal creates such pipelines but does not run them (#453)"}
{"event":"shader_d3dmetal_gap","detail":"pso=compute stage=CS wave_lanes_min=64 atomic64_flags=0x400000: D3DMetal creates such pipelines but does not run them (#453)"}
{"event":"shader_d3dmetal_gap","detail":"garbage"}
"#;
        let rendered = render_trace(log);
        // The #496 per-record list is unchanged.
        assert!(rendered.contains("D3DMetal gaps (4):"), "{rendered}");
        assert!(
            rendered.contains("  pso=compute stage=CS wave_lanes_min=64 atomic64_flags=0x400000"),
            "{rendered}"
        );
        // The additive grouped view.
        assert!(
            rendered.contains("D3DMetal gaps by kind/stage (3):"),
            "{rendered}"
        );
        assert!(
            rendered.contains("      1x  pso=graphics stage=VS"),
            "{rendered}"
        );
        assert!(
            rendered.contains("      2x  pso=compute stage=CS"),
            "{rendered}"
        );
        assert!(
            rendered.contains("          wave_lanes_min=64 atomic64_flags=0x400000 (2x)"),
            "{rendered}"
        );
        assert!(
            rendered.contains("      1x  pso=unknown stage=unknown"),
            "{rendered}"
        );
        assert!(rendered.contains("gaps w/o pso/stage  : 1"), "{rendered}");
        assert!(rendered.contains("gaps w/o constraints : 1"), "{rendered}");
        // First-seen order: the graphics/VS group comes before the compute/CS one.
        let vs = rendered.find("pso=graphics stage=VS").unwrap();
        let cs = rendered.find("      2x  pso=compute stage=CS").unwrap();
        assert!(vs < cs, "{rendered}");
    }

    /// #590: a run with no gap records renders no grouped section at all.
    #[test]
    fn a_run_with_no_gaps_renders_no_grouped_section() {
        let log = r#"{"ts_ms":10,"tid":1,"level":"INFO","sub":"d3d12_xs","event":"shader_gate","detail":"pso=compute stage=CS decision=pass_dxil hr=0x00000000 kind=dxil shader_stage=5 sm=6.6 bytes=1234 dxil=800 accc=0 sfi0=0x4000 wave_ops=1 int64_ops=0 atomic64=typed, wave_lanes=64-64"}"#;
        let rendered = render_trace(log);
        assert!(rendered.contains("Shader gate:"), "{rendered}");
        assert!(!rendered.contains("D3DMetal gaps"), "{rendered}");
        assert!(!rendered.contains("gaps w/o"), "{rendered}");
    }
}
