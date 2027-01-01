use std::{
    env, fs,
    path::{Component, Path, PathBuf},
    process::Command,
};

use super::{report, Result};

pub const FAKE_WORD: &str = "TrialMarigold913";
const WORKER: &str = "--isolated-worker";
const USAGE: &str = "Usage: page_model_trial --aft <aft> [--kit <folder>] --scratch <folder> --out <folder> [--word <literal>] [--fake] <pdf> [more pdfs]";

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Args {
    pub aft: PathBuf,
    pub kit: Option<PathBuf>,
    pub scratch: PathBuf,
    pub out: PathBuf,
    pub word: String,
    pub fake: bool,
    pub pdfs: Vec<PathBuf>,
}

impl Args {
    fn parse() -> Result<Option<Self>> {
        let mut aft = None;
        let mut kit = None;
        let mut scratch = None;
        let mut out = None;
        let mut word = None;
        let mut fake = false;
        let mut pdfs = Vec::new();
        let mut flags = true;
        let mut args = env::args_os().skip(1);
        while let Some(arg) = args.next() {
            let flag = arg.to_str().unwrap_or_default();
            if flags {
                match flag {
                    "--" => {
                        flags = false;
                        continue;
                    }
                    "-h" | "--help" => {
                        println!("{USAGE}\nReal runs need --kit and --word. --fake needs neither.");
                        return Ok(None);
                    }
                    "--fake" => {
                        fake = true;
                        continue;
                    }
                    "--aft" | "--kit" | "--scratch" | "--out" | "--word" => {
                        let value = args
                            .next()
                            .ok_or_else(|| format!("missing value for {flag}"))?;
                        match flag {
                            "--aft" => aft = Some(value.into()),
                            "--kit" => kit = Some(PathBuf::from(value)),
                            "--scratch" => scratch = Some(value.into()),
                            "--out" => out = Some(value.into()),
                            _ => {
                                word =
                                    Some(value.into_string().map_err(|_| "--word must be UTF-8")?)
                            }
                        }
                        continue;
                    }
                    _ if flag.starts_with('-') => {
                        return Err(format!("unknown argument {flag}\n{USAGE}").into())
                    }
                    _ => (),
                }
            }
            pdfs.push(arg.into());
        }
        let (Some(aft), Some(scratch), Some(out)) = (aft, scratch, out) else {
            return Err(USAGE.into());
        };
        if pdfs.is_empty() || (!fake && kit.is_none()) {
            return Err(USAGE.into());
        }
        if !fake && !cfg!(target_os = "macos") {
            return Err("the real kit runs only on macOS; use --fake on Linux".into());
        }
        let word = word
            .or_else(|| fake.then(|| FAKE_WORD.into()))
            .ok_or("real runs need --word <literal>")?;
        if word.trim().is_empty() || word.contains(['\n', '\r']) {
            return Err("--word must be a nonempty single-line literal".into());
        }
        Ok(Some(Self {
            aft,
            kit,
            scratch,
            out,
            word,
            fake,
            pdfs,
        }))
    }
}

pub fn run() -> Result<bool> {
    if env::args_os().nth(1).as_deref() == Some(WORKER.as_ref()) {
        let args = serde_json::from_slice(&fs::read("args.json")?)?;
        return report::run(args);
    }
    let Some(mut args) = Args::parse()? else {
        return Ok(true);
    };
    // Validate before creating even a parent directory. Resolve existing
    // ancestors so a symlink cannot route a fresh path into the installation.
    args.scratch = checked_dir(&args.scratch)?;
    args.out = checked_dir(&args.out)?;
    args.aft = fs::canonicalize(&args.aft)?;
    for path in &mut args.pdfs {
        *path = fs::canonicalize(&*path)?;
    }
    if !args.fake {
        let kit = fs::canonicalize(args.kit.as_ref().unwrap())?;
        if !kit.join("pages.py").is_file() {
            return Err(format!("pages.py not found in {}", kit.display()).into());
        }
        let engine = checked_dir(&args.scratch.join("engine"))?;
        if !engine.starts_with(&args.scratch) {
            return Err("engine directory escapes --scratch".into());
        }
        fs::create_dir_all(engine)?;
        args.kit = Some(kit);
    }
    fs::create_dir_all(&args.scratch)?;
    fs::create_dir_all(&args.out)?;
    let run = tempfile::Builder::new()
        .prefix("aft-trial-")
        .tempdir_in(&args.scratch)?;
    let mut child = Command::new(env::current_exe()?);
    child.arg(WORKER).current_dir(run.path()).env_clear();
    if let Some(path) = env::var_os("PATH") {
        child.env("PATH", path);
    }
    for (name, dir) in [
        ("HOME", "home"),
        ("XDG_CONFIG_HOME", "config"),
        ("XDG_DATA_HOME", "data"),
        ("XDG_CACHE_HOME", "cache"),
        ("XDG_STATE_HOME", "state"),
        ("XDG_RUNTIME_DIR", "runtime"),
        ("AFT_STORAGE_DIR", "storage"),
    ] {
        let path = run.path().join(dir);
        fs::create_dir(&path)?;
        child.env(name, path);
    }
    fs::write(run.path().join("args.json"), serde_json::to_vec(&args)?)?;
    Ok(child.status()?.success())
}

fn checked_dir(path: &Path) -> Result<PathBuf> {
    let target = resolve_dir(path)?;
    let home =
        env::var_os("HOME").ok_or("HOME is required to check the installed CortexKit paths")?;
    for (variable, fallback) in [
        ("XDG_DATA_HOME", ".local/share"),
        ("XDG_STATE_HOME", ".local/state"),
        ("XDG_CONFIG_HOME", ".config"),
        ("XDG_CACHE_HOME", ".cache"),
    ] {
        let default = Path::new(&home).join(fallback);
        let xdg = env::var_os(variable)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute());
        for root in std::iter::once(default).chain(xdg) {
            let protected = resolve_dir(&root.join("cortexkit"))?;
            if target.starts_with(&protected)
                || (cfg!(target_os = "macos")
                    && target
                        .to_string_lossy()
                        .to_lowercase()
                        .starts_with(&format!("{}/", protected.to_string_lossy().to_lowercase())))
                || target
                    .as_os_str()
                    .eq_ignore_ascii_case(protected.as_os_str())
            {
                return Err(format!(
                    "{} is inside the installed CortexKit folder {}",
                    target.display(),
                    protected.display()
                )
                .into());
            }
        }
    }
    Ok(target)
}

fn resolve_dir(path: &Path) -> Result<PathBuf> {
    let path = std::path::absolute(path)?;
    if path.components().any(|part| part == Component::ParentDir) {
        return Err(format!("directory must not contain '..': {}", path.display()).into());
    }
    let mut ancestor = path.as_path();
    loop {
        match fs::canonicalize(ancestor) {
            Ok(real) if real.is_dir() => return Ok(real.join(path.strip_prefix(ancestor)?)),
            Ok(_) => return Err(format!("not a directory: {}", ancestor.display()).into()),
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound && !ancestor.is_symlink() =>
            {
                ancestor = ancestor.parent().ok_or(error)?;
            }
            Err(error) => return Err(format!("{}: {error}", ancestor.display()).into()),
        }
    }
}
