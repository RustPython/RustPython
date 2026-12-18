use core::cmp;
use core::num::NonZeroI32;
use core::str::FromStr;
use lexopt::Arg::{Long, Short, Value};
use lexopt::ValueExt;
use rustpython_vm::{Settings, vm::CheckHashPycsMode};
use std::env;
use std::ffi::OsString;
use std::path::PathBuf;

pub enum RunMode {
    Script(OsString),
    Command(OsString),
    Module(String),
    InstallPip(InstallPipMode),
    Repl,
}

pub enum InstallPipMode {
    /// Install pip using the ensurepip pip module. This has a higher chance of
    /// success, but may not install the latest version of pip.
    Ensurepip,
    /// Install pip using the get-pip.py script, which retrieves the latest pip version.
    /// This can be broken due to incompatibilities with cpython.
    GetPip,
}

impl FromStr for InstallPipMode {
    type Err = &'static str;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "ensurepip" => Ok(Self::Ensurepip),
            "get-pip" => Ok(Self::GetPip),
            _ => Err("--install-pip takes ensurepip or get-pip as first argument"),
        }
    }
}

#[derive(Default)]
struct CliArgs {
    bytes_warning: u8,
    dont_write_bytecode: bool,
    debug: u8,
    ignore_environment: bool,
    inspect: bool,
    isolate: bool,
    optimize: u8,
    safe_path: bool,
    quiet: bool,
    random_hash_seed: bool,
    no_user_site: bool,
    no_site: bool,
    unbuffered: bool,
    verbose: u8,
    warning_control: Vec<String>,
    implementation_option: Vec<String>,
    check_hash_based_pycs: CheckHashPycsMode,

    #[cfg(feature = "flame-it")]
    profile_output: Option<std::ffi::OsString>,
    #[cfg(feature = "flame-it")]
    profile_format: Option<String>,
}

const USAGE_STRING: &str = "\
usage: {PROG} [option] ... [-c cmd | -m mod | file | -] [arg] ...
Options (and corresponding environment variables):
-b     : issue warnings about converting bytes/bytearray to str and comparing
         bytes/bytearray with str or bytes with int. (-bb: issue errors)
-B     : don't write .pyc files on import; also PYTHONDONTWRITEBYTECODE=x
-c cmd : program passed in as string (terminates option list)
-d     : turn on parser debugging output (for experts only, only works on
         debug builds); also PYTHONDEBUG=x
-E     : ignore PYTHON* environment variables (such as PYTHONPATH)
-h     : print this help message and exit (also -? or --help)
-i     : inspect interactively after running script; forces a prompt even
         if stdin does not appear to be a terminal; also PYTHONINSPECT=x
-I     : isolate Python from the user's environment (implies -E and -s)
-m mod : run library module as a script (terminates option list)
-O     : remove assert and __debug__-dependent statements; add .opt-1 before
         .pyc extension; also PYTHONOPTIMIZE=x
-OO    : do -O changes and also discard docstrings; add .opt-2 before
         .pyc extension
-P     : don't prepend a potentially unsafe path to sys.path; also
         PYTHONSAFEPATH
-q     : don't print version and copyright messages on interactive startup
-s     : don't add user site directory to sys.path; also PYTHONNOUSERSITE=x
-S     : don't imply 'import site' on initialization
-u     : force the stdout and stderr streams to be unbuffered;
         this option has no effect on stdin; also PYTHONUNBUFFERED=x
-v     : verbose (trace import statements); also PYTHONVERBOSE=x
         can be supplied multiple times to increase verbosity
-V     : print the Python version number and exit (also --version)
         when given twice, print more information about the build
-W arg : warning control; arg is action:message:category:module:lineno
         also PYTHONWARNINGS=arg
-x     : skip first line of source, allowing use of non-Unix forms of #!cmd
-X opt : set implementation-specific option
-X lazy_imports=all|normal: control global lazy imports (default: normal);
         also PYTHON_LAZY_IMPORTS
--check-hash-based-pycs always|default|never:
         control how Python invalidates hash-based .pyc files
--help-env: print help about Python environment variables and exit
--help-xoptions: print help about implementation-specific -X options and exit
--help-all: print complete help information and exit

RustPython extensions:


Arguments:
file   : program read from script file
-      : program read from stdin (default; interactive mode if a tty)
arg ...: arguments passed to program in sys.argv[1:]
";

fn parse_args() -> Result<(CliArgs, RunMode, Vec<OsString>), lexopt::Error> {
    let mut args = CliArgs::default();
    let mut parser = lexopt::Parser::from_env();
    fn argv(argv0: OsString, mut parser: lexopt::Parser) -> Result<Vec<OsString>, lexopt::Error> {
        // Arguments after the entry point are filesystem-encoded data, not
        // necessarily Unicode. Decode only when constructing Python strings.
        Ok(core::iter::once(argv0).chain(parser.raw_args()?).collect())
    }
    while let Some(arg) = parser.next()? {
        match arg {
            Short('b') => args.bytes_warning += 1,
            Short('B') => args.dont_write_bytecode = true,
            Short('c') => {
                let cmd = parser.value()?;
                return Ok((args, RunMode::Command(cmd), argv("-c".into(), parser)?));
            }
            Short('d') => args.debug += 1,
            Short('E') => args.ignore_environment = true,
            Short('h' | '?') | Long("help") => help(parser),
            Short('i') => args.inspect = true,
            Short('I') => args.isolate = true,
            Short('m') => {
                let module = parser.value()?.string()?;
                let argv = argv("-m".into(), parser)?;
                return Ok((args, RunMode::Module(module), argv));
            }
            Short('O') => args.optimize += 1,
            Short('P') => args.safe_path = true,
            Short('q') => args.quiet = true,
            Short('R') => args.random_hash_seed = true,
            Short('S') => args.no_site = true,
            Short('s') => args.no_user_site = true,
            Short('u') => args.unbuffered = true,
            Short('v') => args.verbose += 1,
            Short('V') | Long("version") => version(),
            Short('W') => args.warning_control.push(parser.value()?.string()?),
            // TODO: Short('x') =>
            Short('X') => args.implementation_option.push(parser.value()?.string()?),

            Long("check-hash-based-pycs") => {
                args.check_hash_based_pycs = parser.value()?.parse()?
            }

            // TODO: make these more specific
            Long("help-env") => help(parser),
            Long("help-xoptions") => help(parser),
            Long("help-all") => help(parser),

            #[cfg(feature = "flame-it")]
            Long("profile-output") => args.profile_output = Some(parser.value()?),
            #[cfg(feature = "flame-it")]
            Long("profile-format") => args.profile_format = Some(parser.value()?.string()?),

            Long("install-pip") => {
                let (mode, argv) = if let Some(val) = parser.optional_value() {
                    (val.parse()?, vec![val])
                } else if let Ok(argv0) = parser.value() {
                    let mode = argv0.parse()?;
                    (mode, argv(argv0, parser)?)
                } else {
                    (
                        InstallPipMode::Ensurepip,
                        ["ensurepip", "--upgrade", "--default-pip"]
                            .map(OsString::from)
                            .into(),
                    )
                };
                return Ok((args, RunMode::InstallPip(mode), argv));
            }
            Value(script_name) => {
                let mode = if script_name == "-" {
                    RunMode::Repl
                } else {
                    RunMode::Script(script_name.clone())
                };
                return Ok((args, mode, argv(script_name, parser)?));
            }
            _ => return Err(arg.unexpected()),
        }
    }
    Ok((args, RunMode::Repl, vec![]))
}

fn help(parser: lexopt::Parser) -> ! {
    let usage = USAGE_STRING.replace("{PROG}", parser.bin_name().unwrap_or("rustpython"));
    print!("{usage}");
    std::process::exit(0);
}

fn version() -> ! {
    println!("Python {}", rustpython_vm::version::RUSTPYTHON_VERSION);
    std::process::exit(0);
}

/// Create settings by examining command line arguments and environment
/// variables.
pub fn parse_opts() -> Result<(Settings, RunMode), lexopt::Error> {
    let (args, mode, argv) = parse_args()?;

    let mut settings = Settings::default();
    if let Err(err) = rustpython_vm::getpath::configure_under_pth(&mut settings) {
        eprintln!("Fatal Python error: cannot configure ._pth paths: {err}");
        std::process::exit(1);
    }
    settings.isolated |= args.isolate;
    settings.ignore_environment = settings.isolated || args.ignore_environment;
    settings.bytes_warning = args.bytes_warning.into();
    if settings.under_pth != Some(rustpython_vm::getpath::UnderPth::Isolated) {
        settings.import_site = !args.no_site;
    }

    let ignore_environment = settings.ignore_environment;

    if !ignore_environment && settings.under_pth.is_none() {
        settings.path_list.extend(get_paths("RUSTPYTHONPATH"));
        let pythonpath = get_paths("PYTHONPATH");
        #[cfg(unix)]
        for path in pythonpath {
            let path = posix_startup_path(path.as_ref())
                .map_err(|err| format!("Failed to make PYTHONPATH entry absolute: {err}"))?;
            settings.path_list.push(path.into_os_string());
        }
        #[cfg(not(unix))]
        settings.path_list.extend(pythonpath);
    }

    // Now process command line flags:

    let get_env = |env| (!ignore_environment).then(|| env::var_os(env)).flatten();

    if settings.under_pth.is_none() {
        settings.home = get_env("PYTHONHOME")
            .filter(|home| !home.is_empty())
            .map(|home| home.to_string_lossy().into_owned());
    }

    let env_count = |env| {
        get_env(env).filter(|v| !v.is_empty()).map_or(0, |val| {
            val.to_str().and_then(|v| v.parse::<u8>().ok()).unwrap_or(1)
        })
    };

    settings.optimize = cmp::max(args.optimize, env_count("PYTHONOPTIMIZE"));
    settings.verbose = cmp::max(args.verbose, env_count("PYTHONVERBOSE"));
    settings.debug = u8::from(cmp::max(args.debug, env_count("PYTHONDEBUG")) != 0);

    #[cfg(windows)]
    {
        // _Py_get_env_flag: nonzero integers and invalid values enable the flag.
        // spell-checker:ignore PYTHONLEGACYWINDOWSFSENCODING
        settings.legacy_windows_fs_encoding = get_env("PYTHONLEGACYWINDOWSFSENCODING")
            .filter(|value| !value.is_empty())
            .is_some_and(|value| {
                value.to_str().and_then(|value| {
                    value
                        .trim_start_matches(|c: char| c.is_ascii_whitespace())
                        .parse::<i32>()
                        .ok()
                }) != Some(0)
            });
    }

    let env_bool = |env| get_env(env).is_some_and(|v| !v.is_empty());
    settings.dev_mode = env_bool("PYTHONDEVMODE");

    settings.user_site_directory =
        !(settings.isolated || args.no_user_site || env_bool("PYTHONNOUSERSITE"));
    settings.quiet = args.quiet;
    settings.write_bytecode = !(args.dont_write_bytecode || env_bool("PYTHONDONTWRITEBYTECODE"));
    settings.safe_path = settings.isolated || args.safe_path || env_bool("PYTHONSAFEPATH");
    settings.inspect = args.inspect || env_bool("PYTHONINSPECT");
    settings.interactive = args.inspect;
    settings.buffered_stdio = !args.unbuffered;

    if let Some(val) = get_env("PYTHONINTMAXSTRDIGITS") {
        settings.int_max_str_digits = match val.to_str().and_then(|s| s.parse().ok()) {
            Some(digits @ (0 | 640..)) => digits,
            _ => {
                error!(
                    "Fatal Python error: config_init_int_max_str_digits: PYTHONINTMAXSTRDIGITS: invalid limit; must be >= 640 or 0 for unlimited.\nPython runtime state: preinitialized"
                );
                std::process::exit(1);
            }
        };
    }

    if let Some(val) = get_env("PYTHON_CPU_COUNT").filter(|val| !val.is_empty()) {
        settings.cpu_count = match parse_cpu_count(val.to_str()) {
            Ok(cpu_count) => cpu_count,
            Err(()) => {
                error!(
                    "Fatal Python error: config_init_cpu_count: \
                     -X cpu_count=n option: n is missing or an invalid number, \
                     n must be greater than 0\n\
                     Python runtime state: preinitialized"
                );
                std::process::exit(1);
            }
        };
    }

    settings.check_hash_pycs_mode = args.check_hash_based_pycs;
    settings.pycache_prefix = get_env("PYTHONPYCACHEPREFIX").filter(|value| !value.is_empty());

    if let Some(val) = get_env("PYTHON_LAZY_IMPORTS").filter(|val| !val.is_empty()) {
        settings.lazy_imports = parse_lazy_imports(val.to_str(), "PYTHON_LAZY_IMPORTS");
    }

    if let Some(value) = get_env("PYTHONPROFILEIMPORTTIME").filter(|value| !value.is_empty()) {
        settings.import_time = parse_import_time(value.to_str(), "PYTHONPROFILEIMPORTTIME");
    }

    if let Some(value) = get_env("PYTHON_FROZEN_MODULES").filter(|value| !value.is_empty()) {
        settings.use_frozen_modules =
            parse_frozen_modules(Some(&value.to_string_lossy()), "PYTHON_FROZEN_MODULES");
    }

    if let Some(val) = get_env("PYTHON_THREAD_INHERIT_CONTEXT").filter(|val| !val.is_empty()) {
        settings.thread_inherit_context = match val.to_str().and_then(parse_thread_inherit_context)
        {
            Some(enabled) => enabled,
            _ => {
                error!(
                    "Fatal Python error: config_init_thread_inherit_context: \
                     PYTHON_THREAD_INHERIT_CONTEXT=N: N is missing or invalid\n\
                     Python runtime state: preinitialized"
                );
                std::process::exit(1);
            }
        };
    }

    // CPython uses the first occurrence of these -X options.
    let mut lazy_imports_option_seen = false;
    let mut import_time_option_seen = false;
    let mut frozen_modules_option_seen = false;
    let mut utf8_option_seen = false;
    let mut pycache_prefix_option_seen = false;
    let mut thread_inherit_context_option_seen = false;
    let mut cpu_count_option_seen = false;
    let xopts = args.implementation_option.into_iter().map(|s| {
        let (name, value) = match s.split_once('=') {
            Some((name, value)) => (name.to_owned(), Some(value)),
            None => (s, None),
        };
        match &*name {
            "dev" => settings.dev_mode = true,
            "pycache_prefix" if !pycache_prefix_option_seen => {
                settings.pycache_prefix = value.filter(|value| !value.is_empty()).map(Into::into);
                pycache_prefix_option_seen = true;
            }
            "importtime" if !import_time_option_seen => {
                settings.import_time = parse_import_time(value, "-X importtime");
                import_time_option_seen = true;
            }
            "frozen_modules" if !frozen_modules_option_seen => {
                settings.use_frozen_modules =
                    parse_frozen_modules(value, "option -X frozen_modules");
                frozen_modules_option_seen = true;
            }
            "faulthandler" => settings.faulthandler = true,
            "warn_default_encoding" => settings.warn_default_encoding = true,
            "utf8" if !utf8_option_seen && !settings.legacy_windows_fs_encoding => {
                settings.utf8_mode = match value {
                    None => 1,
                    Some("1") => 1,
                    Some("0") => 0,
                    _ => {
                        error!(
                            "Fatal Python error: preconfig_init_utf8_mode: \
                             invalid -X utf8 option value\n\
                             Python runtime state: preinitialized"
                        );
                        std::process::exit(1);
                    }
                };
                utf8_option_seen = true;
            }
            "no_sig_int" => settings.install_signal_handlers = false,
            "no_debug_ranges" => settings.code_debug_ranges = false,
            "lazy_imports" if !lazy_imports_option_seen => {
                settings.lazy_imports = parse_lazy_imports(value, "-X lazy_imports");
                lazy_imports_option_seen = true;
            }
            "cpu_count" if !cpu_count_option_seen => {
                settings.cpu_count = match parse_cpu_count(value) {
                    Ok(cpu_count) => cpu_count,
                    Err(()) => {
                        error!(
                            "Fatal Python error: config_init_cpu_count: \
                             -X cpu_count=n option: n is missing or an invalid \
                             number, n must be greater than 0\n\
                             Python runtime state: preinitialized"
                        );
                        std::process::exit(1);
                    }
                };
                cpu_count_option_seen = true;
            }
            "int_max_str_digits" => {
                settings.int_max_str_digits = match value.and_then(|value| value.parse().ok()) {
                    Some(digits) if digits == 0 || digits >= 640 => digits,
                    _ => {
                        error!(
                            "Fatal Python error: config_init_int_max_str_digits: \
                             -X int_max_str_digits: \
                             invalid limit; must be >= 640 or 0 for unlimited.\n\
                             Python runtime state: preinitialized"
                        );
                        std::process::exit(1);
                    }
                };
            }
            "thread_inherit_context" if !thread_inherit_context_option_seen => {
                settings.thread_inherit_context = match value.and_then(parse_thread_inherit_context)
                {
                    Some(enabled) => enabled,
                    _ => {
                        error!(
                            "Fatal Python error: config_init_thread_inherit_context: \
                             -X thread_inherit_context=n: n is missing or invalid\n\
                             Python runtime state: preinitialized"
                        );
                        std::process::exit(1);
                    }
                };
                thread_inherit_context_option_seen = true;
            }
            _ => {}
        }
        (name, value.map(str::to_owned))
    });
    settings.xoptions.extend(xopts);

    if !settings.legacy_windows_fs_encoding
        && !utf8_option_seen
        && let Some(val) = get_env("PYTHONUTF8").filter(|value| !value.is_empty())
    {
        settings.utf8_mode = match val.to_str() {
            Some("1") => 1,
            Some("0") => 0,
            _ => {
                error!(
                    "Fatal Python error: preconfig_init_utf8_mode: \
                     invalid PYTHONUTF8 environment variable value\n\
                     Python runtime state: preinitialized"
                );
                std::process::exit(1);
            }
        };
    }

    // CPython validates the first frozen_modules option before initialization,
    // then getpath's config dictionary round-trip keeps the last occurrence.
    if let Some((_, value)) = settings
        .xoptions
        .iter()
        .rev()
        .find(|(name, _)| name == "frozen_modules")
    {
        settings.use_frozen_modules =
            parse_frozen_modules(value.as_deref(), "option -X frozen_modules");
    }

    // Resolve utf8_mode if not explicitly set by PYTHONUTF8 or -X utf8.
    // CPython 3.15 defaults to UTF-8 mode (PEP 686).
    // Users can set PYTHONUTF8=0 or -X utf8=0 to disable.
    if cfg!(windows) && settings.legacy_windows_fs_encoding {
        settings.utf8_mode = 0;
    }
    if settings.utf8_mode < 0 {
        settings.utf8_mode = 1;
    }

    settings.warn_default_encoding =
        settings.warn_default_encoding || env_bool("PYTHONWARNDEFAULTENCODING");
    settings.faulthandler = settings.faulthandler || env_bool("PYTHONFAULTHANDLER");
    if env_bool("PYTHONNODEBUGRANGES") {
        settings.code_debug_ranges = false;
    }
    // Parse PYTHONIOENCODING=encoding[:errors]
    if let Some(val) = get_env("PYTHONIOENCODING")
        && let Some(val_str) = val.to_str()
        && !val_str.is_empty()
    {
        if let Some((enc, err)) = val_str.split_once(':') {
            if !enc.is_empty() {
                settings.stdio_encoding = Some(enc.to_owned());
            }
            if !err.is_empty() {
                settings.stdio_errors = Some(err.to_owned());
            }
        } else {
            settings.stdio_encoding = Some(val_str.to_owned());
        }
    }

    // Lowest to highest priority; exact duplicate options keep their first position.
    let mut add_warning = |warning: String| {
        if !settings.warnoptions.contains(&warning) {
            settings.warnoptions.push(warning);
        }
    };
    if settings.dev_mode {
        add_warning("default".to_owned());
        settings.faulthandler = true;
    }
    if let Some(val) = get_env("PYTHONWARNINGS")
        && let Some(val_str) = val.to_str()
    {
        for warning in val_str.split(',').filter(|warning| !warning.is_empty()) {
            add_warning(warning.to_owned());
        }
    }
    for warning in args.warning_control {
        add_warning(warning);
    }
    if settings.bytes_warning > 0 {
        let warn = if settings.bytes_warning > 1 {
            "error::BytesWarning"
        } else {
            "default::BytesWarning"
        };
        add_warning(warn.to_owned());
    }

    settings.hash_seed = match (!args.random_hash_seed)
        .then(|| get_env("PYTHONHASHSEED"))
        .flatten()
    {
        Some(s) if s == "random" || s.is_empty() => None,
        Some(s) => {
            let seed = s.parse_with(|s| {
                s.parse::<u32>().map_err(|_| {
                    "Fatal Python init error: PYTHONHASHSEED must be \
                    \"random\" or an integer in range [0; 4294967295]"
                })
            })?;
            Some(seed)
        }
        None => None,
    };

    settings.argv = argv;

    #[cfg(feature = "flame-it")]
    {
        settings.profile_output = args.profile_output;
        settings.profile_format = args.profile_format;
    }

    Ok((settings, mode))
}

/// `-X cpu_count` / `PYTHON_CPU_COUNT`: a count above zero, or `"default"`.
/// `Ok(None)` leaves the count to the host. Zero, negatives, and values above
/// `i32::MAX` are rejected.
/// = config_init_cpu_count
fn parse_cpu_count(value: Option<&str>) -> Result<Option<NonZeroI32>, ()> {
    match value {
        None => Err(()),
        Some("default") => Ok(None),
        Some(number) => parse_startup_decimal(number)
            .filter(|count| *count > 0)
            .and_then(NonZeroI32::new)
            .map(Some)
            .ok_or(()),
    }
}

// CPython uses strtol/wcstol here: signed decimal, leading C whitespace,
// and no trailing input. An empty -X value is parsed as zero; an empty
// environment variable is ignored before it reaches this helper.
fn parse_startup_decimal(value: &str) -> Option<i32> {
    if value.is_empty() {
        Some(0)
    } else {
        value
            .trim_start_matches([' ', '\t', '\n', '\r', '\x0b', '\x0c'])
            .parse()
            .ok()
    }
}

fn parse_thread_inherit_context(value: &str) -> Option<bool> {
    match parse_startup_decimal(value)? {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

fn parse_frozen_modules(value: Option<&str>, source: &str) -> bool {
    match value {
        None | Some("" | "on") => true,
        Some("off") => false,
        _ => {
            eprintln!(
                "Fatal Python error: config_init_import: bad value for {source} (expected \"on\" or \"off\")"
            );
            std::process::exit(1);
        }
    }
}

/// = config_init_import_time
fn parse_import_time(value: Option<&str>, source: &str) -> u8 {
    let value = value
        .and_then(|value| {
            value
                .trim_start_matches([' ', '\t', '\n', '\r', '\x0b', '\x0c'])
                .parse::<i32>()
                .ok()
        })
        .unwrap_or(1);
    if !(0..=2).contains(&value) {
        let numeric = if source == "PYTHONPROFILEIMPORTTIME" {
            "numeric "
        } else {
            ""
        };
        eprintln!(
            "Fatal Python error: config_init_import_time: {source}: \
             {numeric}values other than 1 and 2 are reserved for future use.\n\
             Python runtime state: preinitialized\n"
        );
        std::process::exit(1);
    }
    value as u8
}

/// = config_init_lazy_imports
fn parse_lazy_imports(value: Option<&str>, source: &str) -> i8 {
    match value {
        Some("normal") => -1,
        Some("all") => 1,
        _ => {
            eprintln!(
                "Fatal Python error: config_init_lazy_imports: \
                 {source}: invalid value; expected 'all' or 'normal'\n\
                 Python runtime state: preinitialized\n"
            );
            std::process::exit(1);
        }
    }
}

fn get_paths(env_variable_name: &str) -> impl Iterator<Item = OsString> + '_ {
    env::var_os(env_variable_name)
        .filter(|v| !v.is_empty())
        .into_iter()
        .flat_map(|paths| {
            split_paths(&paths)
                .map(PathBuf::into_os_string)
                .collect::<Vec<_>>()
        })
}

#[cfg(unix)]
fn posix_startup_path(path: &std::path::Path) -> std::io::Result<std::path::PathBuf> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Component, PathBuf};

    // CPython normalizes the input before adding the startup working directory.
    let raw = path.as_os_str().as_bytes();
    let root = if raw.starts_with(b"//") && !raw.starts_with(b"///") {
        "//"
    } else if raw.starts_with(b"/") {
        "/"
    } else {
        ""
    };
    let mut parts = Vec::<&OsStr>::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => parts.push(part),
            Component::ParentDir if parts.last().is_some_and(|part| *part != "..") => {
                parts.pop();
            }
            Component::ParentDir if root.is_empty() => parts.push(OsStr::new("..")),
            _ => {}
        }
    }
    let mut result = if root.is_empty() {
        let cwd = std::env::current_dir()?;
        if cwd.as_os_str() == "/" && !parts.is_empty() {
            PathBuf::from("//")
        } else {
            cwd
        }
    } else {
        PathBuf::from(root)
    };
    result.extend(parts);
    Ok(result)
}

#[cfg(not(target_os = "wasi"))]
pub(crate) use env::split_paths;
#[cfg(target_os = "wasi")]
pub(crate) fn split_paths<T: AsRef<std::ffi::OsStr> + ?Sized>(
    s: &T,
) -> impl Iterator<Item = std::path::PathBuf> + '_ {
    let s = s.as_ref().as_encoded_bytes();
    s.split(|b| *b == b':').map(|x| {
        unsafe { std::ffi::OsStr::from_encoded_bytes_unchecked(x) }
            .to_owned()
            .into()
    })
}

/// Remove common whitespace prefix from all lines in a string.
///
/// This is like textwrap.dedent, and is used to process -c's code
/// argument.  It's different from ruff's dedent, which does not
/// distinguish between tab and space characters when dedenting.
pub(crate) fn dedent(input: &str) -> String {
    let mut prefix: Option<String> = None;
    let isspace = |c| c == ' ' || c == '\t';

    // All-whitespace lines become empty.
    let deblanked: Vec<&str> = input
        .lines()
        .map(|line| if line.chars().all(isspace) { "" } else { line })
        .collect();

    // Find maximum common whitespace prefix, if any.
    for line in &deblanked {
        if line.is_empty() {
            continue;
        }
        if let Some(ref mut pstr) = prefix {
            for (i, (c, pc)) in line.chars().zip(pstr.chars()).enumerate() {
                // It's okay if `line` is shorter than `pstr`.  At
                // least one char in `line` must be non-whitespace,
                // and if `line` is shorter than `pstr`, this
                // non-whitespace char will be compared to a
                // whitespace char, and loop will terminate.
                if c != pc {
                    pstr.truncate(i);
                    break;
                }
            }
        } else {
            let mut pstr = String::new();
            for c in line.chars() {
                if isspace(c) {
                    pstr.push(c);
                } else {
                    break;
                }
            }
            prefix = Some(pstr);
            continue;
        }
    }

    if let Some(pstr) = prefix {
        // Strip common prefix.
        deblanked
            .iter()
            .map(|line| {
                if line.is_empty() {
                    String::from("")
                } else {
                    // All non-empty lines start with pstr, must be at
                    // least pstr.len() long.
                    String::from(line.get(pstr.len()..).unwrap())
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        // No prefix found: all lines blank.
        deblanked.join("\n")
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::posix_startup_path;
    use std::env;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    #[test]
    fn pythonpath_normalizes_before_making_absolute() {
        for (source, expected) in [
            (&b"//not-a-directory/../x"[..], &b"//x"[..]),
            (b"////not-a-directory/./x", b"/not-a-directory/x"),
            (b"/../../x", b"/x"),
            (b"/a/../\xff", b"/\xff"),
        ] {
            assert_eq!(
                posix_startup_path(Path::new(OsStr::from_bytes(source)))
                    .unwrap()
                    .as_os_str()
                    .as_bytes(),
                expected,
            );
        }
        let cwd = env::current_dir().unwrap();
        assert_eq!(posix_startup_path(Path::new("")).unwrap(), cwd);
        assert_eq!(
            posix_startup_path(Path::new("not-a-directory/..")).unwrap(),
            cwd
        );
        let expected = if cwd.as_os_str() == "/" {
            b"//../target".to_vec()
        } else {
            cwd.join("../target").as_os_str().as_bytes().to_vec()
        };
        assert_eq!(
            posix_startup_path(Path::new("../not-a-directory/../target"))
                .unwrap()
                .as_os_str()
                .as_bytes(),
            expected,
        );
    }
}
