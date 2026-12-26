//! Path configuration for RustPython (ref: Modules/getpath.py)
//!
//! This module implements Python path calculation logic following getpath.py.
//! It uses landmark-based search to locate prefix, exec_prefix, and stdlib directories.
//!
//! The main entry point is `init_path_config()` which computes Paths from Settings.

use crate::vm::{Paths, Settings};
use std::env;
#[cfg(unix)]
use std::ffi::OsStr;
use std::ffi::OsString;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

// Platform-specific landmarks (ref: getpath.py PLATFORM CONSTANTS)

#[cfg(not(windows))]
mod platform {
    use crate::stdlib::sys::sys::{ABIFLAGS, PLATLIBDIR};
    use crate::version;

    pub(super) const BUILDDIR_TXT: &str = "pybuilddir.txt";
    pub(super) const VENV_LANDMARK: &str = "pyvenv.cfg";
    pub(super) const BUILDSTDLIB_LANDMARK: &str = "Lib/os.py";
    pub(super) const DEFAULT_PROGRAM_NAME: &str = "python3";

    pub(super) fn stdlib_subdir() -> String {
        format!(
            "{PLATLIBDIR}/python{}.{}{ABIFLAGS}",
            version::MAJOR,
            version::MINOR
        )
    }

    pub(super) fn stdlib_landmarks() -> [String; 2] {
        let subdir = stdlib_subdir();
        [format!("{subdir}/os.py"), format!("{subdir}/os.pyc")]
    }

    pub(super) fn platstdlib_landmark() -> String {
        format!("{}/lib-dynload", stdlib_subdir())
    }

    pub(super) fn zip_landmark() -> String {
        format!(
            "{PLATLIBDIR}/python{}{}{ABIFLAGS}.zip",
            version::MAJOR,
            version::MINOR
        )
    }
}

#[cfg(windows)]
mod platform {
    use crate::version;

    pub(super) const BUILDDIR_TXT: &str = "pybuilddir.txt";
    pub(super) const BUILD_LANDMARK: &str = "Modules\\Setup.local";
    pub(super) const VENV_LANDMARK: &str = "pyvenv.cfg";
    pub(super) const BUILDSTDLIB_LANDMARK: &str = "Lib\\os.py";
    pub(super) const STDLIB_SUBDIR: &str = "Lib";
    pub(super) const DEFAULT_PROGRAM_NAME: &str = "python";

    pub(super) fn stdlib_landmarks() -> [String; 2] {
        ["Lib\\os.py".into(), "Lib\\os.pyc".into()]
    }

    pub(super) fn platstdlib_landmark() -> String {
        "DLLs".into()
    }

    pub(super) fn zip_landmark() -> String {
        format!("python{}{}.zip", version::MAJOR, version::MINOR)
    }
}

// Helper functions (ref: getpath.py HELPER FUNCTIONS)

/// Search upward from a directory for landmark files/directories
/// Returns the directory where a landmark was found
fn search_up<P, F>(start: P, landmarks: &[&str], test: F) -> Option<PathBuf>
where
    P: AsRef<Path>,
    F: Fn(&Path) -> bool,
{
    let mut current = start.as_ref().to_path_buf();
    loop {
        for landmark in landmarks {
            let path = current.join(landmark);
            if test(&path) {
                return Some(current);
            }
        }
        if !current.pop() {
            return None;
        }
    }
}

/// Search upward for a file landmark
fn search_up_file<P: AsRef<Path>>(start: P, landmarks: &[&str]) -> Option<PathBuf> {
    search_up(start, landmarks, |p| p.is_file())
}

/// Search upward for a directory landmark
#[cfg(not(windows))]
fn search_up_dir<P: AsRef<Path>>(start: P, landmarks: &[&str]) -> Option<PathBuf> {
    search_up(start, landmarks, |p| p.is_dir())
}

/// = getpath_abspath
///
/// Like `_Py_abspath`, joins without normalizing the result again.
#[cfg(unix)]
pub fn abspath(path: &OsStr) -> io::Result<OsString> {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    let path = normpath(path.as_bytes());
    if path.starts_with(b"/") {
        return Ok(OsString::from_vec(path));
    }
    let mut abspath = crate::host_env::os::current_dir()?
        .into_os_string()
        .into_vec();
    if !path.is_empty() && path != b"." {
        abspath.push(b'/');
        abspath.extend_from_slice(&path);
    }
    Ok(OsString::from_vec(abspath))
}

/// = _Py_normpath_and_size on POSIX
pub(crate) fn normpath(path: &[u8]) -> Vec<u8> {
    if path.is_empty() {
        return Vec::new();
    }
    let mut buf = path.to_vec();
    let size = buf.len();
    let (drvsize, rootsize) = skiproot(&buf);
    let mut p1 = drvsize + rootsize;
    let mut p2 = p1;
    let min_p2 = p2.saturating_sub(1);
    let mut last_c = if drvsize + rootsize > 0 {
        buf[min_p2]
    } else {
        b'\0'
    };

    if p1 < size && buf[p1] == b'.' && sep_or_end(&buf, p1 + 1, size) {
        p1 += 1;
        last_c = if p1 < size { buf[p1] } else { b'\0' };
        while p1 < size && buf[p1] == b'/' {
            p1 += 1;
        }
    }

    while p1 < size {
        let c = buf[p1];
        if last_c == b'/' {
            if c == b'.' {
                let sep_at_1 = sep_or_end(&buf, p1 + 1, size);
                let sep_at_2 = !sep_at_1 && sep_or_end(&buf, p1 + 2, size);
                if sep_at_2 && p1 + 1 < size && buf[p1 + 1] == b'.' {
                    let mut p3 = p2;
                    while p3 != min_p2 && {
                        p3 -= 1;
                        buf[p3] == b'/'
                    } {}
                    while p3 != min_p2 && buf[p3 - 1] != b'/' {
                        p3 -= 1;
                    }
                    if p2 == min_p2
                        || (buf.get(p3) == Some(&b'.')
                            && buf.get(p3 + 1) == Some(&b'.')
                            && (p3 + 2 >= size || buf[p3 + 2] == b'/'))
                    {
                        buf[p2] = b'.';
                        p2 += 1;
                        buf[p2] = b'.';
                        p2 += 1;
                        last_c = b'.';
                    } else if buf.get(p3) == Some(&b'/') {
                        p2 = p3 + 1;
                    } else {
                        p2 = p3;
                    }
                    p1 += 1;
                } else if sep_at_1 {
                } else {
                    buf[p2] = c;
                    p2 += 1;
                    last_c = c;
                }
            } else if c != b'/' {
                buf[p2] = c;
                p2 += 1;
                last_c = c;
            }
        } else {
            buf[p2] = c;
            p2 += 1;
            last_c = c;
        }
        p1 += 1;
    }

    if p2 != min_p2 {
        while p2 != 0 {
            p2 -= 1;
            if p2 == min_p2 || buf[p2] != b'/' {
                break;
            }
        }
        buf.truncate(p2 + 1);
    } else if p2 > 0 {
        buf.truncate(p2);
    } else {
        buf.clear();
    }
    buf
}

/// = _Py_skiproot on POSIX
fn skiproot(path: &[u8]) -> (usize, usize) {
    if path.first() != Some(&b'/') {
        return (0, 0);
    }
    let c1 = path.get(1).copied().unwrap_or(b'\0');
    let c2 = path.get(2).copied().unwrap_or(b'\0');
    if c1 != b'/' || c2 == b'/' {
        (0, 1)
    } else {
        (0, 2)
    }
}

fn sep_or_end(path: &[u8], idx: usize, size: usize) -> bool {
    idx >= size || path[idx] == b'/'
}

// Path computation functions

/// A detected ._pth file's effect on standalone CLI path configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnderPth {
    /// A zero-byte file changes home and ignores environment paths only.
    Empty,
    /// At least one input line replaces paths and enables isolated mode.
    Isolated,
}

/// Discover standalone CLI ._pth configuration before reading environment options.
/// Embedded applications retain explicit Settings and do not perform this discovery.
pub fn configure_under_pth(settings: &mut Settings) -> io::Result<()> {
    let Some(executable) = get_executable_path() else {
        return Ok(());
    };
    #[cfg(unix)]
    let resolved = resolve_executable_symlinks(&executable).filter(|path| *path != executable);
    #[cfg(not(unix))]
    let resolved: Option<PathBuf> = None;
    for mut candidate in core::iter::once(executable).chain(resolved) {
        if cfg!(windows)
            && candidate.extension().is_some_and(|ext| {
                ext.as_encoded_bytes().eq_ignore_ascii_case(b"exe")
                    || ext.as_encoded_bytes().eq_ignore_ascii_case(b"dll")
            })
        {
            candidate.set_extension("");
        }
        candidate.as_mut_os_string().push("._pth");
        #[cfg(any(not(target_arch = "wasm32"), target_os = "wasi"))]
        let file = crate::host_env::fs::open(&candidate);
        #[cfg(all(target_arch = "wasm32", not(target_os = "wasi")))]
        let file = std::fs::File::open(&candidate);
        let Ok(file) = file else { continue };
        let mut content = Vec::new();
        file.take(32 * 1024).read_to_end(&mut content)?;
        if content.len() >= 32 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "cannot read ._pth file of 32KB or larger during initialization",
            ));
        }
        // Settings currently stores paths as String, not surrogate-capable text.
        // Reject unsupported encoding rather than changing paths or ignoring isolation.
        let content = core::str::from_utf8(&content).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "non-UTF-8 ._pth paths are unsupported",
            )
        })?;
        let parent = std::path::absolute(candidate.parent().unwrap_or_else(|| Path::new(".")))?;
        let mut search_paths = Vec::new();
        let mut import_site = false;
        for line in content.lines() {
            let line = line.split('#').next().unwrap_or_default().trim();
            if line.is_empty() {
                continue;
            }
            if line == "import site" {
                import_site = true;
            } else if line.starts_with("import ") {
                eprintln!("unsupported 'import' line in ._pth file");
            } else {
                let joined = parent.join(line);
                let double_root = cfg!(unix)
                    && joined
                        .to_str()
                        .is_some_and(|path| path.starts_with("//") && !path.starts_with("///"));
                let mut normalized = PathBuf::new();
                for part in joined.components() {
                    match part {
                        std::path::Component::ParentDir => {
                            normalized.pop();
                        }
                        std::path::Component::CurDir => {}
                        _ => normalized.push(part.as_os_str()),
                    }
                }
                if double_root && let Ok(relative) = normalized.strip_prefix("/") {
                    normalized = Path::new("//").join(relative);
                }
                search_paths.push(
                    normalized
                        .to_str()
                        .ok_or_else(|| {
                            io::Error::new(
                                io::ErrorKind::InvalidData,
                                "non-UTF-8 ._pth paths are unsupported",
                            )
                        })?
                        .to_owned(),
                );
            }
        }
        let home = parent
            .to_str()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "non-UTF-8 ._pth directory is unsupported",
                )
            })?
            .to_owned();
        settings.home = Some(home);
        if content.is_empty() {
            // getpath.py detects this file but skips its final `if pth:` block.
            settings.under_pth = Some(UnderPth::Empty);
            return Ok(());
        }
        settings.under_pth = Some(UnderPth::Isolated);
        settings.path_list = search_paths.into_iter().map(OsString::from).collect();
        settings.isolated = true;
        settings.ignore_environment = true;
        settings.user_site_directory = false;
        settings.safe_path = true;
        settings.import_site = import_site;
        return Ok(());
    }
    Ok(())
}

/// Compute path configuration from Settings
///
/// This function should be called before interpreter initialization.
/// It returns a Paths struct with all computed path values.
pub fn init_path_config(settings: &Settings) -> Paths {
    let mut paths = Paths {
        program_name: program_name(),
        ..Paths::default()
    };

    // Step 0: Get executable path
    let executable = get_executable_path();
    let real_executable = executable
        .as_ref()
        .map_or_default(|p| p.to_string_lossy().into_owned());

    // Step 1: Check for PYTHONEXECUTABLE / __PYVENV_LAUNCHER__
    // When set, these are used as sys.executable and when searching for venvs.
    // The argv0 path is kept as the base executable for prefix calculation.
    let exe_dir = if let Some(override_exe) = env_executable_override() {
        paths.executable.clone_from(&override_exe);
        paths.base_executable = real_executable;
        PathBuf::from(&override_exe).parent().map(PathBuf::from)
    } else {
        paths.executable = real_executable;
        executable
            .as_ref()
            .and_then(|p| p.parent().map(PathBuf::from))
    };

    // A readable pyvenv.cfg establishes the environment even without a home key.
    let (venv_prefix, configured_home) = detect_venv(exe_dir.as_ref());
    // Explicit PYTHONHOME takes precedence over the configuration's home key,
    // including its influence on _base_executable.
    let explicit_home = settings.home.as_deref().filter(|home| !home.is_empty());
    let home_dir = if explicit_home.is_some() {
        None
    } else {
        configured_home
    };
    let base_executable = paths
        .base_executable
        .is_empty()
        .then(|| calculate_base_executable(executable.as_ref(), home_dir.as_ref()));
    #[cfg(unix)]
    let base_executable_dir = home_dir.as_ref().and_then(|_| {
        base_executable
            .as_deref()
            .filter(|base| base.is_file())
            .and_then(Path::parent)
    });
    #[cfg(not(unix))]
    let base_executable_dir = None;
    #[cfg(unix)]
    let search_dir = {
        let base_search_dir = if home_dir.is_some() {
            // Keep searching from home if the launcher target has no pure
            // stdlib, but retain its directory for the platform search below.
            base_executable_dir
                .filter(|dir| {
                    dir.join(platform::BUILDDIR_TXT).is_file()
                        || find_prefix_landmark(dir).is_some()
                })
                .map(PathBuf::from)
        } else if venv_prefix.is_some() && explicit_home.is_none() && base_executable.is_some() {
            // A no-home environment uses the target installation for landmarks,
            // while _base_executable retains the invoked executable spelling.
            executable
                .as_deref()
                .and_then(resolve_executable_symlinks)
                .and_then(|resolved| resolved.parent().map(PathBuf::from))
        } else {
            None
        };
        base_search_dir.or(home_dir).or(exe_dir)
    };
    #[cfg(not(unix))]
    let search_dir = home_dir.or(exe_dir);
    let build_prefix = explicit_home
        .is_none()
        .then(|| detect_build_directory(search_dir.as_ref()))
        .flatten();
    let home_prefixes = explicit_home.map(|home| {
        home.split_once(if cfg!(windows) { ';' } else { ':' })
            .unwrap_or((home, home))
    });
    paths.base_prefix = home_prefixes
        .map(|(prefix, _)| prefix)
        .filter(|prefix| !prefix.is_empty())
        .map_or_else(
            || calculate_prefix(search_dir.as_ref(), build_prefix.as_ref()),
            str::to_owned,
        );
    paths.base_exec_prefix = home_prefixes
        .map(|(_, exec_prefix)| exec_prefix)
        .filter(|exec_prefix| !exec_prefix.is_empty())
        .map_or_else(
            || {
                calculate_exec_prefix(
                    base_executable_dir,
                    search_dir.as_deref(),
                    &paths.base_prefix,
                )
            },
            str::to_owned,
        );
    // The venv overlays public prefixes, not the base library search paths.
    if let Some(venv) = venv_prefix {
        paths.prefix = venv.to_string_lossy().into_owned();
        paths.exec_prefix.clone_from(&paths.prefix);
    } else {
        paths.prefix.clone_from(&paths.base_prefix);
        paths.exec_prefix.clone_from(&paths.base_exec_prefix);
    }
    if let Some(base_executable) = base_executable {
        paths.base_executable = base_executable.to_string_lossy().into_owned();
    }
    paths.module_search_paths = if settings.under_pth == Some(UnderPth::Isolated) {
        settings.path_list.clone()
    } else {
        build_module_search_paths(settings, &paths.base_prefix, &paths.base_exec_prefix)
    };
    paths.stdlib_dir = calculate_stdlib_dir(&paths.base_prefix);

    paths
}

/// Identify an uninstalled RustPython source library independently of the
/// executable location (Cargo permits targets outside the source tree).
pub(crate) fn source_directory(paths: &Paths) -> Option<&Path> {
    let library = Path::new(paths.stdlib_dir.as_deref()?);
    let source = library.parent()?;
    (library.file_name()? == "Lib" && source.join("crates/vm/Cargo.toml").is_file())
        .then_some(source)
}

/// Get default prefix value used when landmark search fails.
///
/// A compile-time `RUSTPYTHON_PREFIX` always wins. Otherwise POSIX uses the
/// conventional install prefix, while Windows has no meaningful compile-time
/// prefix and falls back to the executable's directory (ref: getpath.py).
///
/// A bare drive root must never be returned on Windows: pip walks up from
/// `<prefix>/Lib/site-packages` and would otherwise probe the drive root for
/// writability, which fails for standard users (see issue #8246).
fn default_prefix(exe_dir: Option<&PathBuf>) -> String {
    if let Some(prefix) = std::option_env!("RUSTPYTHON_PREFIX") {
        return prefix.to_owned();
    }

    if cfg!(windows) {
        if let Some(dir) = exe_dir {
            return dir.to_string_lossy().into_owned();
        }
        // Executable directory is unknown; use a valid absolute root as a last
        // resort rather than a drive-relative bare "C:".
        "C:\\".to_owned()
    } else {
        "/usr/local".to_owned()
    }
}

/// Detect virtual environment by looking for pyvenv.cfg
/// Returns (venv_prefix, home_dir from pyvenv.cfg)
fn detect_venv(exe_dir: Option<&PathBuf>) -> (Option<PathBuf>, Option<PathBuf>) {
    // Try exe_dir/../pyvenv.cfg first (standard venv layout: venv/bin/python)
    if let Some(dir) = exe_dir
        && let Some(venv_dir) = dir.parent()
    {
        let cfg = venv_dir.join(platform::VENV_LANDMARK);
        if let Some(home) = parse_pyvenv_home(&cfg) {
            return (Some(venv_dir.to_path_buf()), home.map(PathBuf::from));
        }
    }

    // Try exe_dir/pyvenv.cfg (alternative layout)
    if let Some(dir) = exe_dir {
        let cfg = dir.join(platform::VENV_LANDMARK);
        if let Some(home) = parse_pyvenv_home(&cfg) {
            return (Some(dir.clone()), home.map(PathBuf::from));
        }
    }

    (None, None)
}

/// Detect if running from a build directory
#[cfg(not(windows))]
fn detect_build_directory(exe_dir: Option<&PathBuf>) -> Option<PathBuf> {
    let dir = exe_dir?;
    // CPython 3.15.2 only searches for a build stdlib after seeing the
    // executable-adjacent build marker. A bare ancestor Lib is not a marker.
    dir.join(platform::BUILDDIR_TXT).is_file().then(|| {
        search_up_file(dir, &[platform::BUILDSTDLIB_LANDMARK]).unwrap_or_else(|| dir.clone())
    })
}

#[cfg(windows)]
fn detect_build_directory(exe_dir: Option<&PathBuf>) -> Option<PathBuf> {
    let dir = exe_dir?;

    // Check for pybuilddir.txt (indicates build directory)
    if dir.join(platform::BUILDDIR_TXT).exists() {
        return Some(dir.clone());
    }

    // Check for Modules/Setup.local (build landmark)
    if dir.join(platform::BUILD_LANDMARK).exists() {
        return Some(dir.clone());
    }

    // Search up for Lib/os.py (build stdlib landmark)
    search_up_file(dir, &[platform::BUILDSTDLIB_LANDMARK])
}

/// Calculate prefix by searching for landmarks
fn calculate_prefix(exe_dir: Option<&PathBuf>, build_prefix: Option<&PathBuf>) -> String {
    // 1. If build directory detected, use it
    if let Some(bp) = build_prefix {
        return bp.to_string_lossy().into_owned();
    }

    exe_dir
        .and_then(|dir| find_prefix_landmark(dir))
        .map_or_else(
            || default_prefix(exe_dir),
            |prefix| prefix.to_string_lossy().into_owned(),
        )
}

fn find_prefix_landmark(dir: &Path) -> Option<PathBuf> {
    let zip = platform::zip_landmark();
    search_up_file(dir, &[&zip]).or_else(|| {
        let landmarks = platform::stdlib_landmarks();
        let refs = landmarks.each_ref().map(String::as_str);
        search_up_file(dir, &refs)
    })
}

/// Calculate exec_prefix
fn calculate_exec_prefix(
    base_executable_dir: Option<&Path>,
    exe_dir: Option<&Path>,
    prefix: &str,
) -> String {
    #[cfg(windows)]
    {
        // Windows: exec_prefix == prefix
        let _ = (base_executable_dir, exe_dir);
        prefix.to_owned()
    }

    #[cfg(not(windows))]
    {
        // Prefer the platform library under prefix before executable ancestors.
        let landmark = platform::platstdlib_landmark();
        if Path::new(prefix).join(&landmark).is_dir() {
            return prefix.to_owned();
        }
        for dir in [
            base_executable_dir.filter(|&base| Some(base) != exe_dir),
            exe_dir,
        ]
        .into_iter()
        .flatten()
        {
            if let Some(exec_prefix) = search_up_dir(dir, &[&landmark]) {
                return exec_prefix.to_string_lossy().into_owned();
            }
        }
        // Fallback: same as prefix
        prefix.to_owned()
    }
}

/// Resolve final-component links without resolving directory aliases (ref: getpath.c).
#[cfg(unix)]
fn resolve_executable_symlinks(executable: &Path) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;

    let mut path = executable.to_path_buf();
    // CPython rejects 40 successful hops, matching the Linux 4.2 kernel limit.
    for _ in 0..40 {
        let Ok(target) = std::fs::read_link(&path) else {
            return Some(path);
        };
        if target.is_absolute() {
            path = target;
            continue;
        }

        // Match getpath.c's raw dirname join, then normalize lexically without
        // resolving directory symlinks or losing a double-leading-slash root.
        let bytes = path.as_os_str().as_bytes();
        let end = bytes.iter().rposition(|&b| b == b'/');
        let dirname = &bytes[..end.unwrap_or(bytes.len())];
        let mut joined = PathBuf::from(std::ffi::OsStr::from_bytes(dirname));
        // Filesystem text uses UTF-8/surrogateescape; count characters, not bytes.
        let multiple_chars =
            core::str::from_utf8(dirname).map_or(dirname.len() > 1, |s| s.chars().nth(1).is_some());
        if multiple_chars && !dirname.ends_with(b"/") {
            joined.as_mut_os_string().push("/");
        }
        joined.as_mut_os_string().push(target.as_os_str());
        let bytes = joined.as_os_str().as_bytes();
        let double_root = bytes.starts_with(b"//") && !bytes.starts_with(b"///");
        path.clear();
        for component in joined.components() {
            if component == std::path::Component::ParentDir
                && !path.as_os_str().is_empty()
                && !path.ends_with("..")
            {
                path.pop();
            } else if component != std::path::Component::CurDir {
                path.push(component.as_os_str());
            }
        }
        if double_root {
            path = Path::new("//").join(path.strip_prefix("/").ok()?);
        }
    }
    None
}

/// Calculate base_executable
fn calculate_base_executable(executable: Option<&PathBuf>, home_dir: Option<&PathBuf>) -> PathBuf {
    if let (Some(exe), Some(home)) = (executable, home_dir)
        && let Some(exe_name) = exe.file_name()
    {
        // Like getpath.py, resolve the executable's final links once, without
        // following creator metadata or another environment's configuration.
        #[cfg(unix)]
        if let Some(resolved) = resolve_executable_symlinks(exe)
            && resolved.as_os_str() != exe.as_os_str()
        {
            return resolved;
        }

        let base = home.join(exe_name);
        #[cfg(not(windows))]
        if !base.is_file() {
            for name in [
                format!("python{}", crate::version::MAJOR),
                format!("python{}.{}", crate::version::MAJOR, crate::version::MINOR),
            ] {
                let candidate = home.join(name);
                if candidate.is_file() {
                    return candidate;
                }
            }
        }
        return base;
    }

    // Otherwise, base_executable == executable
    executable.cloned().unwrap_or_default()
}

/// Calculate stdlib_dir (sys._stdlib_dir)
/// Returns None if the stdlib directory doesn't exist
fn calculate_stdlib_dir(prefix: &str) -> Option<String> {
    let stdlib_dir = Path::new(prefix).join(cfg_select! {
        windows => platform::STDLIB_SUBDIR,
        _ => platform::stdlib_subdir(),
    });

    if stdlib_dir.is_dir() {
        Some(stdlib_dir.to_string_lossy().into_owned())
    } else {
        None
    }
}

/// Add compiled-in library paths after environment entries and the default ZIP.
/// Preserve an embedding hook's custom search order by appending instead when
/// the calculated paths have already been replaced or modified.
pub fn add_build_time_paths(settings: &Settings, paths: &mut Paths, extra: Vec<String>) {
    if settings.under_pth.is_some() {
        return;
    }
    let calculated =
        build_module_search_paths(settings, &paths.base_prefix, &paths.base_exec_prefix);
    let index = if paths.module_search_paths == calculated {
        settings.path_list.len() + 1
    } else {
        paths.module_search_paths.len()
    };
    paths
        .module_search_paths
        .splice(index..index, extra.into_iter().map(OsString::from));
}

/// Build the complete module_search_paths (sys.path)
fn build_module_search_paths(
    settings: &Settings,
    prefix: &str,
    exec_prefix: &str,
) -> Vec<OsString> {
    let mut paths = Vec::new();

    // 1. PYTHONPATH/RUSTPYTHONPATH from settings
    paths.extend(settings.path_list.iter().cloned());

    // 2. ZIP file path
    let zip_path = PathBuf::from(prefix).join(platform::zip_landmark());
    paths.push(zip_path.into_os_string());

    // 3. stdlib and platstdlib directories
    #[cfg(not(windows))]
    {
        // POSIX: stdlib first, then lib-dynload
        let stdlib_dir = PathBuf::from(prefix).join(platform::stdlib_subdir());
        paths.push(stdlib_dir.into_os_string());

        let platstdlib = PathBuf::from(exec_prefix).join(platform::platstdlib_landmark());
        paths.push(platstdlib.into_os_string());
    }

    #[cfg(windows)]
    {
        // Windows: DLLs first, then Lib
        let platstdlib = PathBuf::from(exec_prefix).join(platform::platstdlib_landmark());
        paths.push(platstdlib.into_os_string());

        let stdlib_dir = PathBuf::from(prefix).join(platform::STDLIB_SUBDIR);
        paths.push(stdlib_dir.into_os_string());
    }

    paths
}

/// `PYTHONEXECUTABLE` takes precedence over `__PYVENV_LAUNCHER__`.
/// An empty value is ignored.
fn env_executable_override() -> Option<String> {
    for name in ["PYTHONEXECUTABLE", "__PYVENV_LAUNCHER__"] {
        if let Ok(value) = crate::host_env::os::var(name)
            && !value.is_empty()
        {
            return Some(value);
        }
    }
    None
}

/// CALCULATE program_name: `argv[0]`, with the executable suffix added when
/// only the suffixed file exists.
fn program_name() -> OsString {
    let program_name = env::args_os()
        .next()
        .filter(|arg| !arg.is_empty())
        .unwrap_or_else(|| platform::DEFAULT_PROGRAM_NAME.into());
    if cfg!(windows)
        && !program_name
            .to_string_lossy()
            .to_lowercase()
            .ends_with(".exe")
    {
        let mut suffixed = program_name.clone();
        suffixed.push(".exe");
        if Path::new(&suffixed).is_file() {
            return suffixed;
        }
    }
    program_name
}

/// Get the current executable path
fn get_executable_path() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        // CreateProcess permits argv[0] to differ from the executable filename.
        // Like CPython's GetModuleFileNameW, use the loaded image's path.
        env::current_exe().ok()
    }
    #[cfg(all(not(windows), not(target_arch = "wasm32")))]
    {
        let exec_arg = env::args_os().next()?;
        crate::host_env::fs::which(exec_arg)
    }
    #[cfg(target_arch = "wasm32")]
    {
        let exec_arg = env::args_os().next()?;
        Some(PathBuf::from(exec_arg))
    }
}

/// Parse pyvenv.cfg and extract the 'home' key value
// Outer None means unreadable; Some(None) is a valid configuration without home.
fn parse_pyvenv_home(pyvenv_cfg: &Path) -> Option<Option<String>> {
    #[cfg(any(not(target_arch = "wasm32"), target_os = "wasi"))]
    let content = crate::host_env::fs::read_to_string(pyvenv_cfg).ok()?;
    #[cfg(all(target_arch = "wasm32", not(target_os = "wasi")))]
    let content = std::fs::read_to_string(pyvenv_cfg).ok()?;

    for line in content.lines() {
        if let Some((key, value)) = line.split_once('=')
            && key.trim().eq_ignore_ascii_case("home")
        {
            return Some(Some(value.trim().to_string()));
        }
    }

    Some(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn executable_is_the_loaded_image() {
        assert_eq!(get_executable_path(), env::current_exe().ok());
    }

    #[cfg(unix)]
    #[test]
    fn abspath_normalizes_before_joining_the_working_directory() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};

        let absolute = |path: &[u8]| abspath(OsStr::from_bytes(path)).unwrap().into_vec();
        for (source, expected) in [
            (&b"//not-a-directory/../x"[..], &b"//x"[..]),
            (b"////not-a-directory/./x", b"/not-a-directory/x"),
            (b"/../../x", b"/x"),
            (b"/a/../\xff", b"/\xff"),
        ] {
            assert_eq!(absolute(source), expected);
        }

        let cwd = crate::host_env::os::current_dir()
            .unwrap()
            .into_os_string()
            .into_vec();
        for source in [&b""[..], b".", b"not-a-directory/.."] {
            assert_eq!(absolute(source), cwd);
        }
        assert_eq!(
            absolute(b"../not-a-directory/../target"),
            [&cwd[..], b"/../target"].concat()
        );
    }

    #[test]
    fn build_time_paths_follow_configured_paths_and_zip() {
        for configured in [
            vec![],
            vec![OsString::from("first"), OsString::from("second")],
        ] {
            let settings = Settings {
                path_list: configured,
                ..Settings::default()
            };
            let calculated = build_module_search_paths(&settings, "prefix", "exec-prefix");
            let mut paths = Paths {
                base_prefix: "prefix".to_owned(),
                base_exec_prefix: "exec-prefix".to_owned(),
                module_search_paths: calculated.clone(),
                ..Paths::default()
            };
            let extra = vec!["build-first".to_owned(), "build-second".to_owned()];
            add_build_time_paths(&settings, &mut paths, extra.clone());
            let boundary = settings.path_list.len() + 1;
            let mut expected = calculated[..boundary].to_vec();
            expected.extend(extra.into_iter().map(OsString::from));
            expected.extend_from_slice(&calculated[boundary..]);
            assert_eq!(paths.module_search_paths, expected);
        }
    }

    #[test]
    fn build_time_paths_preserve_custom_search_order() {
        let settings = Settings {
            path_list: vec!["configured".into()],
            ..Settings::default()
        };
        let mut modified = build_module_search_paths(&settings, "prefix", "exec-prefix");
        modified.push("custom".into());
        for custom in [vec![], modified] {
            let mut paths = Paths {
                base_prefix: "prefix".to_owned(),
                base_exec_prefix: "exec-prefix".to_owned(),
                module_search_paths: custom.clone(),
                ..Paths::default()
            };
            add_build_time_paths(&settings, &mut paths, vec!["build".to_owned()]);
            let mut expected = custom;
            expected.push("build".into());
            assert_eq!(paths.module_search_paths, expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn posix_install_uses_one_abi_tagged_layout() -> io::Result<()> {
        use crate::host_env::{fs, os};
        use crate::stdlib::sys::sys::{ABIFLAGS, PLATLIBDIR};
        use crate::version;

        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        let root = os::temp_dir().join(format!("rustpython-getpath-{}", os::process_id()));
        fs::create_dir(&root)?;
        let root = Fixture(root);
        let prefix = root.0.join("install");
        let bin = prefix.join("bin");
        fs::create_dir_all(&bin)?;

        let lib = prefix.join(PLATLIBDIR);
        let untagged = lib.join(format!("python{}.{}", version::MAJOR, version::MINOR));
        let untagged_zip = lib.join(format!("python{}{}.zip", version::MAJOR, version::MINOR));
        fs::create_dir_all(&untagged)?;
        fs::create(untagged.join("os.py"))?;
        fs::create(&untagged_zip)?;

        let explicit_home = Settings {
            home: Some(prefix.to_string_lossy().into_owned()),
            ..Settings::default()
        };
        let paths = init_path_config(&explicit_home);
        let tagged = lib.join(format!(
            "python{}.{}{ABIFLAGS}",
            version::MAJOR,
            version::MINOR
        ));
        let zip = lib.join(format!(
            "python{}{}{ABIFLAGS}.zip",
            version::MAJOR,
            version::MINOR
        ));
        let dynload = tagged.join("lib-dynload");
        assert_eq!(paths.stdlib_dir, None);
        assert_eq!(
            paths.module_search_paths,
            [&zip, &tagged, &dynload].map(|path| path.as_os_str().to_owned())
        );

        // A closer untagged install cannot override the tagged landmark above it.
        let nested = bin.join("nested");
        let source_lib = root.0.join("Lib");
        fs::create_dir(&source_lib)?;
        fs::create(source_lib.join("os.py"))?;
        let nested_legacy = nested.join(PLATLIBDIR).join(untagged.file_name().unwrap());
        fs::create_dir_all(&nested_legacy)?;
        fs::create(nested_legacy.join("os.py"))?;
        fs::create_dir_all(&dynload)?;
        fs::create(tagged.join("os.py"))?;
        let build_prefix = detect_build_directory(Some(&nested));
        assert!(build_prefix.is_none());
        assert_eq!(
            calculate_prefix(Some(&nested), build_prefix.as_ref()),
            paths.base_prefix
        );
        assert_eq!(
            calculate_exec_prefix(None, Some(&nested), &paths.base_prefix),
            paths.base_prefix
        );
        assert_eq!(
            init_path_config(&explicit_home).stdlib_dir.as_deref(),
            tagged.to_str()
        );

        // The tagged ZIP also works on its own as the prefix landmark.
        fs::remove_file(tagged.join("os.py"))?;
        fs::create(zip)?;
        assert_eq!(calculate_prefix(Some(&nested), None), paths.base_prefix);

        // After finding an executable-adjacent build marker, use the build Lib.
        fs::create(nested.join(platform::BUILDDIR_TXT))?;
        assert_eq!(detect_build_directory(Some(&nested)), Some(root.0.clone()));
        Ok(())
    }

    #[test]
    fn init_path_config_basic() {
        let settings = Settings::default();
        let paths = init_path_config(&settings);
        // Just verify it doesn't panic and returns valid paths
        assert!(!paths.prefix.is_empty());
    }

    #[test]
    fn search_up() {
        // Test with a path that doesn't have any landmarks
        let result = search_up_file(
            crate::host_env::os::temp_dir(),
            &["nonexistent_landmark_xyz"],
        );
        assert!(result.is_none());
    }

    #[test]
    fn default_prefix_basic() {
        let prefix = default_prefix(None);
        assert!(!prefix.is_empty());
    }
}
