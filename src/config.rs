use crate::args;
use crate::error::CliError;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

/// Poll credentials for one notifier channel,
/// pinned into a context file the same way `bucket_id`/`tenant_id` already
/// are. Written by `listen --acquire`, read by every later `listen` call —
/// see `commands::listen`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct NotifierChannel {
    pub channel_id: String,
    pub token: String,
    pub notifier_base_url: String,
}

/// One context: everything a command needs to reach one buckette-core (and,
/// for `listen`, one notifier channel). A config file holds one of these at
/// its top level — the *unnamed* context, which is the whole file for every
/// file written before named contexts existed — plus any number of named
/// ones under `contexts`; see `ContextFile`.
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
pub struct FileConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bucket_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notifier_channel: Option<NotifierChannel>,
    /// The control-plane side of a context, for the commands that talk to
    /// it instead of buckette-core (`attribution`): its base URL, a
    /// control-plane API key (`cpk_...`, never a tenant's `bk_...`), and
    /// which of the account's tenants to act on (control-plane's tenant
    /// id, the core tenant id, or the tenant's name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_plane_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_plane_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_plane_tenant: Option<String>,
}

impl FileConfig {
    /// No field set at all — what `config init` treats as "nothing to
    /// overwrite" and `config list` treats as "no unnamed context here".
    pub fn is_empty(&self) -> bool {
        self.api_key.is_none()
            && self.base_url.is_none()
            && self.tenant_id.is_none()
            && self.bucket_id.is_none()
            && self.notifier_channel.is_none()
            && self.control_plane_url.is_none()
            && self.control_plane_key.is_none()
            && self.control_plane_tenant.is_none()
    }
}

/// A whole config file: the unnamed context flattened at the top level (so a
/// pre-alias file parses unchanged and still means what it meant), plus
/// kubectl-style named contexts and which one is current.
///
/// Which context a command uses, highest first: `--alias <name>`, then the
/// `BUCKETTE_ALIAS` environment variable, then `current_context` (set by
/// `config use`), then the unnamed top-level one — kubectl's `--context` /
/// `KUBECONFIG` split: the variable lets one shell or process target a
/// context without rewriting the file's shared default.
/// Reads and writes follow the same rule on purpose — `config pin` and
/// `listen --acquire` write into exactly the context the next `status` or
/// `listen` would read from, so a notifier channel is pinned per context,
/// not per file. One context per command; nothing fans out across several.
#[derive(Debug, Default, Deserialize, Serialize)]
pub struct ContextFile {
    #[serde(flatten)]
    pub unnamed: FileConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_context: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub contexts: BTreeMap<String, FileConfig>,
}

/// The environment variable naming a context, below `--alias` and above
/// the file's `current_context`.
pub const ALIAS_ENV: &str = "BUCKETTE_ALIAS";

/// The name `ALIAS_ENV` had before the rebrand. Still read when the new
/// one is unset or empty, so a shell or an MCP server configuration
/// exporting it keeps working; when both are set the new name wins.
pub const LEGACY_ALIAS_ENV: &str = "BUDGETZ_ALIAS"; // rebrand:keep

/// The context names this invocation was given from outside the file: the
/// `--alias` flag and the `BUCKETTE_ALIAS` variable (or its pre-rebrand
/// name, see `LEGACY_ALIAS_ENV`). Empty means unset for both, like every
/// other empty field here. Kept apart rather than merged into one name so
/// an error can say where a bad name came from, and so only the flag may
/// create a context on write.
#[derive(Debug, Default, Clone)]
pub struct Selector {
    pub flag: Option<String>,
    pub env: Option<String>,
    /// Which variable `env` was read from, so a message names the one the
    /// user actually set. `None` reads as `ALIAS_ENV`.
    pub env_var: Option<&'static str>,
}

impl Selector {
    /// `--alias` from `args`, `BUCKETTE_ALIAS` (else its old name) from
    /// the process environment.
    pub fn from_args(args: &HashMap<String, String>) -> Self {
        Selector {
            flag: args::value(args, "alias").map(str::to_string),
            ..Selector::env_only()
        }
    }

    /// An explicit name, as `config use`/`remove` take it: the flag only.
    pub fn flag(name: &str) -> Self {
        Selector {
            flag: Some(name.to_string()),
            ..Selector::default()
        }
    }

    /// The variable only, ignoring any flag — what a command that doesn't
    /// pass `--alias` would run against.
    pub fn env_only() -> Self {
        match alias_from(|name| std::env::var(name).ok()) {
            Some((var, value)) => Selector { flag: None, env: Some(value), env_var: Some(var) },
            None => Selector::default(),
        }
    }

    /// The name of the variable `env` came from.
    pub fn env_name(&self) -> &'static str {
        self.env_var.unwrap_or(ALIAS_ENV)
    }
}

/// The context name the environment gives, with the variable it was read
/// from: `BUCKETTE_ALIAS` first, the pre-rebrand name only when that one
/// is unset. Empty counts as unset for each, so an empty new variable does
/// not mask a set old one. Takes the lookup as an argument so the order is
/// testable without touching the process environment.
pub fn alias_from(lookup: impl Fn(&str) -> Option<String>) -> Option<(&'static str, String)> {
    [ALIAS_ENV, LEGACY_ALIAS_ENV]
        .into_iter()
        .find_map(|var| lookup(var).filter(|s| !s.is_empty()).map(|v| (var, v)))
}

/// Where the selected name came from, for error messages.
enum Source {
    Flag,
    /// The environment, with the name of the variable that was set.
    Env(&'static str),
    File,
}

impl ContextFile {
    /// The name of the context a command runs against, `None` meaning the
    /// unnamed top-level one: `--alias` > `BUCKETTE_ALIAS` >
    /// `current_context` > unnamed. The one place that order lives, so
    /// reads and writes can't drift apart. An empty `current_context`
    /// counts as unset, same as every other empty field in this file.
    pub fn selected_name<'a>(&'a self, sel: &'a Selector) -> Option<&'a str> {
        self.selected(sel).map(|(name, _)| name)
    }

    fn selected<'a>(&'a self, sel: &'a Selector) -> Option<(&'a str, Source)> {
        let nonempty = |v: &'a Option<String>| v.as_deref().filter(|s| !s.is_empty());
        nonempty(&sel.flag)
            .map(|n| (n, Source::Flag))
            .or_else(|| nonempty(&sel.env).map(|n| (n, Source::Env(sel.env_name()))))
            .or_else(|| nonempty(&self.current_context).map(|n| (n, Source::File)))
    }

    /// The context to read from. A name that isn't in `contexts` is an
    /// error rather than a silent fall-through to the unnamed context —
    /// running against a different tenant than the one asked for is the
    /// failure this whole mechanism exists to prevent. That holds wherever
    /// the name came from, the environment variable included.
    pub fn select<'a>(&'a self, sel: &'a Selector) -> Result<(Option<&'a str>, &'a FileConfig), CliError> {
        match self.selected(sel) {
            None => Ok((None, &self.unnamed)),
            Some((name, source)) => self
                .contexts
                .get(name)
                .map(|c| (Some(name), c))
                .ok_or_else(|| CliError::Auth(self.missing_context(name, source))),
        }
    }

    /// The context to write into. An explicit `--alias` that doesn't exist
    /// yet is created (as `config init --alias` and `listen --acquire
    /// --alias` need); a dangling `BUCKETTE_ALIAS` or `current_context` is
    /// still an error, since nobody asked for that name on this invocation
    /// — a variable exported in some shell and a typo in it would otherwise
    /// quietly mint a context.
    pub fn select_mut(&mut self, sel: &Selector) -> Result<(Option<String>, &mut FileConfig), CliError> {
        let (name, source) = match self.selected(sel) {
            None => return Ok((None, &mut self.unnamed)),
            Some((name, source)) => (name.to_string(), source),
        };
        if matches!(source, Source::Flag) {
            return Ok((Some(name.clone()), self.contexts.entry(name).or_default()));
        }
        if !self.contexts.contains_key(&name) {
            return Err(CliError::Auth(self.missing_context(&name, source)));
        }
        let ctx = self.contexts.get_mut(&name).expect("checked just above");
        Ok((Some(name), ctx))
    }

    fn missing_context(&self, name: &str, source: Source) -> String {
        let source = match source {
            Source::Flag => "--alias".to_string(),
            Source::Env(var) => format!("the {var} environment variable"),
            Source::File => "current_context (set by `config use`)".to_string(),
        };
        let known = if self.contexts.is_empty() {
            "this file has no named contexts".to_string()
        } else {
            format!(
                "known: {}",
                self.contexts.keys().map(String::as_str).collect::<Vec<_>>().join(", ")
            )
        };
        format!("{source} names context '{name}', which isn't in this config file ({known})")
    }
}

/// How to name a context in output: `context 'prod'`, or the unnamed one.
pub fn context_label(name: Option<&str>) -> String {
    match name {
        Some(n) => format!("context '{n}'"),
        None => "the unnamed top-level context".to_string(),
    }
}

pub struct Resolved {
    pub api_key: String,
    pub base_url: String,
    /// Whether `base_url` is the local default because neither a flag nor
    /// the context named one.
    pub base_url_defaulted: bool,
    pub bucket_id: Option<String>,
    /// Which config file, if any, contributed to this resolution — for
    /// `config check` to report, so precedence issues are diagnosable instead
    /// of just "it worked" / "it didn't".
    pub file_source: Option<PathBuf>,
    /// Which context inside that file, `None` meaning the unnamed one.
    pub context: Option<String>,
}

/// A resolved notifier channel to poll — the `listen`-specific analogue of
/// `Resolved` above, kept separate since it shares only the file-resolution
/// machinery, not the api-key/bucket-id fields.
pub struct ResolvedNotifier {
    pub channel_id: String,
    pub token: String,
    pub notifier_base_url: String,
}

/// The product was renamed buckette -> buckette (2026-10). Files written
/// under the old name keep being read: each lookup tries the new name first
/// and falls back to the old one, so an existing install needs no migration.
pub const SIBLING_CONFIG_NAMES: [&str; 2] = ["buckette-cli.json", "budgetz-cli.json"]; // rebrand:keep
pub const HOME_CONFIG_PATHS: [&str; 2] = [".config/buckette/context.json", ".config/budgetz/context.json"];

/// First existing candidate, in order.
fn first_existing(dir: &std::path::Path, names: &[&str]) -> Option<PathBuf> {
    names.iter().map(|n| dir.join(n)).find(|p| p.is_file())
}

fn sibling_config_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    first_existing(exe.parent()?, &SIBLING_CONFIG_NAMES)
}

fn interactive_context_path() -> Option<PathBuf> {
    let home = std::env::var("HOME").ok()?;
    first_existing(&PathBuf::from(home), &HOME_CONFIG_PATHS)
}

/// The write target under `home`: the file that already exists (new name
/// first), else the new name. Writing to an existing old-name file rather
/// than creating a second one keeps a single source of truth per machine.
fn default_path_in(home: &std::path::Path) -> PathBuf {
    first_existing(home, &HOME_CONFIG_PATHS).unwrap_or_else(|| home.join(HOME_CONFIG_PATHS[0]))
}

/// Where `config init` writes by default, and where `listen --acquire`
/// pins a freshly created channel when no `--path` is given. Exported
/// (rather than kept private to `commands::config`) so both call sites
/// agree on one definition instead of two copies drifting apart.
pub fn default_path() -> Result<PathBuf, CliError> {
    let home = std::env::var("HOME").map_err(|_| {
        CliError::Usage("cannot determine home directory (HOME not set); pass --path explicitly".into())
    })?;
    Ok(default_path_in(&PathBuf::from(home)))
}

pub(crate) fn load(path: &PathBuf) -> Result<ContextFile, CliError> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| CliError::Auth(format!("reading {path:?}: {e}")))?;
    serde_json::from_str(&raw).map_err(|e| CliError::Auth(format!("parsing {path:?}: {e}")))
}

/// Writes a whole `ContextFile` to `path` (creating parent directories and
/// restricting permissions to 0600 on unix, same as the original `config
/// init` did inline) — the one place either `config init` or `listen
/// --acquire` should reach to persist a context file, so the permissions/
/// directory-creation behavior can't drift between the two call sites.
///
/// Atomic: written to a sibling temp file first, then renamed into place,
/// so a reader (or a crash mid-write) never sees a truncated or half-written
/// file — `rename` within one directory is a single filesystem operation.
/// This alone doesn't stop two writers from losing one of their updates
/// (see `with_lock` for that); it only stops a *torn* write.
pub(crate) fn write_file(path: &PathBuf, file: &ContextFile) -> Result<(), CliError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| CliError::Usage(format!("creating {parent:?}: {e}")))?;
    }
    let body = serde_json::to_string_pretty(file).expect("ContextFile always serializes");
    let tmp_path = sibling_path(path, &format!(".tmp.{}", std::process::id()));
    std::fs::write(&tmp_path, body).map_err(|e| CliError::Usage(format!("writing {tmp_path:?}: {e}")))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp_path, path).map_err(|e| CliError::Usage(format!("writing {path:?}: {e}")))?;
    Ok(())
}

/// `path` with `suffix` appended to its file name — used for both the temp
/// file `write_file` renames into place and the sibling `.lock` file below.
fn sibling_path(path: &PathBuf, suffix: &str) -> PathBuf {
    let mut os = path.clone().into_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

/// Holds an advisory lock on a sibling `<path>.lock` file for the duration
/// of `f`, so a whole load -> modify -> write sequence runs as one unit —
/// two processes pinning different named contexts of one shared file can no
/// longer race and have one process's write clobber the other's (they used
/// to: `save_notifier_channel`/`pin_bucket_id`/`init`/`use`/`remove` each
/// read-modified-wrote the *whole* file with nothing serializing them).
///
/// `flock`, via `libc`, on the lock file's fd on unix, and the standard
/// library's file lock elsewhere (Rust 1.89): held for as long as
/// `lock_file` stays open, released on drop or process exit even on a crash
/// mid-`f`.
pub(crate) fn with_lock<T>(path: &PathBuf, f: impl FnOnce() -> Result<T, CliError>) -> Result<T, CliError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| CliError::Usage(format!("creating {parent:?}: {e}")))?;
    }
    let lock_path = sibling_path(path, ".lock");
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .open(&lock_path)
        .map_err(|e| CliError::Usage(format!("opening lock file {lock_path:?}: {e}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let fd = lock_file.as_raw_fd();
        // SAFETY: fd is a valid, open file descriptor owned by `lock_file`
        // for the duration of this call.
        if unsafe { libc::flock(fd, libc::LOCK_EX) } != 0 {
            return Err(CliError::Usage(format!(
                "locking {lock_path:?}: {}",
                std::io::Error::last_os_error()
            )));
        }
        let result = f();
        // SAFETY: same fd, still open; unlocking is best-effort and also
        // happens implicitly when `lock_file` is dropped below.
        let _ = unsafe { libc::flock(fd, libc::LOCK_UN) };
        drop(lock_file);
        result
    }
    #[cfg(not(unix))]
    {
        lock_file.lock().map_err(|e| CliError::Usage(format!("locking {lock_path:?}: {e}")))?;
        let result = f();
        drop(lock_file);
        result
    }
}

/// Which file to read: `--path` (pins one specific file, skipping
/// auto-discovery) > sibling config file next to the binary (agents-exe
/// deployment tier) > ~/.config/buckette/context.json (human/interactive tier).
pub fn discover(args: &HashMap<String, String>) -> Option<PathBuf> {
    args::value(args, "path")
        .map(PathBuf::from)
        .or_else(sibling_config_path)
        .or_else(interactive_context_path)
}

/// Discovers the file and picks the context in it (see `ContextFile` for
/// which). `--alias` with no file to look it up in is an error, not a
/// silent "resolve from flags only".
fn load_selected(args: &HashMap<String, String>) -> Result<(Option<PathBuf>, ContextFile), CliError> {
    let file_source = discover(args);
    let file = match &file_source {
        Some(p) => load(p)?,
        None => {
            let sel = Selector::from_args(args);
            let named = match (&sel.flag, &sel.env) {
                (Some(alias), _) => Some(format!("--alias {alias} given")),
                (None, Some(alias)) => Some(format!("{}={alias} set", sel.env_name())),
                (None, None) => None,
            };
            if let Some(named) = named {
                return Err(CliError::Auth(format!(
                    "{named}, but no config file found (no --path, no sibling \
                     buckette-cli.json, no ~/.config/buckette/context.json)"
                )));
            }
            ContextFile::default()
        }
    };
    Ok((file_source, file))
}

/// Precedence: explicit `run` args > the selected context of the discovered
/// file (see `discover` for which file, `ContextFile` for which context).
///
/// An empty string is treated as "not provided" everywhere here, both for
/// args and for file fields — some agents-exe callers send every optional
/// arg with an empty string rather than omitting it, and no field here has
/// a meaningful empty value.
pub fn resolve(args: &HashMap<String, String>) -> Result<Resolved, CliError> {
    let (file_source, file) = load_selected(args)?;
    let sel = Selector::from_args(args);
    let (context, selected) = file.select(&sel)?;
    let context = context.map(str::to_string);
    let nonempty = |v: &Option<String>| v.clone().filter(|s| !s.is_empty());
    let file_api_key = nonempty(&selected.api_key);
    let file_base_url = nonempty(&selected.base_url);
    let file_bucket_id = nonempty(&selected.bucket_id);

    let api_key = args::value(args, "api-key")
        .map(str::to_string)
        .or(file_api_key)
        .ok_or_else(|| {
            let mut msg = "no API key: pass --api-key, or set one in a sibling buckette-cli.json \
                 (next to this binary) or ~/.config/buckette/context.json"
                .to_string();
            // The likeliest cause once named contexts exist: the file has
            // them, but nothing picked one and the unnamed context is empty.
            if context.is_none() && !file.contexts.is_empty() {
                let names = file.contexts.keys().map(String::as_str).collect::<Vec<_>>().join(", ");
                msg.push_str(&format!(
                    " — this file has named contexts ({names}) but none is selected; pass \
                     --alias <name>, set {ALIAS_ENV}=<name>, or run `config use --alias <name>`"
                ));
            }
            // Where a key comes from at all, for a first run.
            msg.push_str(&format!(
                ". {} (see `help --topic config`)",
                crate::commands::help::KEY_AND_HOST
            ));
            CliError::Auth(msg)
        })?;

    let base_url = args::value(args, "base-url")
        .map(str::to_string)
        .or(file_base_url);
    let base_url_defaulted = base_url.is_none();
    let base_url = base_url.unwrap_or_else(|| "http://localhost:8080".to_string());

    let bucket_id = args::value(args, "bucket-id").map(str::to_string).or(file_bucket_id);

    Ok(Resolved {
        api_key,
        base_url,
        base_url_defaulted,
        bucket_id,
        file_source,
        context,
    })
}

/// Same file- and context-resolution precedence as `resolve` above
/// (explicit args > `--path` > sibling config > interactive context file,
/// then `--alias` > `BUCKETTE_ALIAS` > `current_context` > unnamed), but over the
/// `notifier_channel` field instead of api-key/bucket-id — see
/// `commands::listen`.
pub fn resolve_notifier(args: &HashMap<String, String>) -> Result<ResolvedNotifier, CliError> {
    let (_, file) = load_selected(args)?;
    let sel = Selector::from_args(args);
    let file_channel = file.select(&sel)?.1.notifier_channel.clone();

    let channel_id = args::value(args, "channel-id")
        .map(str::to_string)
        .or_else(|| file_channel.as_ref().map(|c| c.channel_id.clone()))
        .ok_or_else(|| {
            CliError::Usage(
                "listen needs --channel-id, --channel-token and --notifier-url, or a channel \
                 already pinned by a prior `listen --acquire`"
                    .into(),
            )
        })?;
    let token = args::value(args, "channel-token")
        .map(str::to_string)
        .or_else(|| file_channel.as_ref().map(|c| c.token.clone()))
        .ok_or_else(|| CliError::Usage("listen needs --channel-token (or a pinned channel)".into()))?;
    let notifier_base_url = args::value(args, "notifier-url")
        .map(str::to_string)
        .or_else(|| file_channel.as_ref().map(|c| c.notifier_base_url.clone()))
        .unwrap_or_else(|| "http://localhost:8095".to_string());

    Ok(ResolvedNotifier {
        channel_id,
        token,
        notifier_base_url,
    })
}

/// What a control-plane command (`attribution`) needs, resolved like
/// `resolve`: explicit flags, then the selected context of the discovered
/// file. `tenant` is what the caller named, not yet matched against the
/// account's tenants (see `commands::attribution::tenant_id`);
/// `core_tenant_id` is the context's buckette-core `tenant_id`, the fallback
/// used to pick a tenant when none is named.
pub struct ResolvedControlPlane {
    pub base_url: String,
    pub api_key: String,
    pub tenant: Option<String>,
    pub core_tenant_id: Option<String>,
}

pub const DEFAULT_CONTROL_PLANE_URL: &str = "http://localhost:8090";

pub fn resolve_control_plane(args: &HashMap<String, String>) -> Result<ResolvedControlPlane, CliError> {
    let (_, file) = load_selected(args)?;
    let sel = Selector::from_args(args);
    let (_, selected) = file.select(&sel)?;
    let nonempty = |v: &Option<String>| v.clone().filter(|s| !s.is_empty());
    let pick = |flag: &str, field: &Option<String>| args::value(args, flag).map(str::to_string).or_else(|| nonempty(field));

    let api_key = pick("control-plane-key", &selected.control_plane_key).ok_or_else(|| {
        CliError::Auth(
            "no control-plane API key: pass --control-plane-key cpk_..., or store one with \
             `config pin --control-plane-key cpk_...`. A cpk_ key is minted in the buckette \
             Console (https://console.buckette.co, Account > Account keys) or with control-plane's \
             device flow; a tenant key (bk_...) does not work here (see `help --topic attribution`)"
                .into(),
        )
    })?;
    let base_url = pick("control-plane-url", &selected.control_plane_url)
        .unwrap_or_else(|| DEFAULT_CONTROL_PLANE_URL.to_string());
    Ok(ResolvedControlPlane {
        base_url,
        api_key,
        tenant: pick("tenant", &selected.control_plane_tenant),
        core_tenant_id: nonempty(&selected.tenant_id),
    })
}

/// Where every write lands: `--path` if given, else the default interactive
/// context file — deliberately never the sibling agents-exe config, which
/// an operator populates by hand.
pub fn write_target(args: &HashMap<String, String>) -> Result<PathBuf, CliError> {
    match args::value(args, "path") {
        Some(p) => Ok(PathBuf::from(p)),
        None => default_path(),
    }
}

/// The file at `path` if it exists, else an empty one to write into.
pub fn load_or_default(path: &PathBuf) -> Result<ContextFile, CliError> {
    if path.exists() {
        load(path)
    } else {
        Ok(ContextFile::default())
    }
}

/// Field-level update of the selected context (see `ContextFile`) in the
/// write-target file, creating the file if it doesn't exist yet — a merge,
/// not the full rewrite `config init` does. Returns where it wrote, for the
/// caller to report. Locked (`with_lock`) across load -> modify -> write so
/// a concurrent writer of a different context can't drop this one's update.
fn update_selected(
    args: &HashMap<String, String>,
    f: impl FnOnce(&mut FileConfig),
) -> Result<(PathBuf, Option<String>), CliError> {
    let path = write_target(args)?;
    with_lock(&path, || {
        let mut file = load_or_default(&path)?;
        let (context, selected) = file.select_mut(&Selector::from_args(args))?;
        f(selected);
        write_file(&path, &file)?;
        Ok((path.clone(), context))
    })
}

/// Field-level update of just `bucket_id` — `config init --force` would
/// otherwise need every field re-supplied, api_key included, or it goes
/// blank.
pub fn pin_bucket_id(args: &HashMap<String, String>, bucket_id: &str) -> Result<(PathBuf, Option<String>), CliError> {
    update_selected(args, |ctx| ctx.bucket_id = Some(bucket_id.to_string()))
}

/// Field-level update of the control-plane fields given (others kept).
pub fn pin_control_plane(
    args: &HashMap<String, String>,
    url: Option<&str>,
    key: Option<&str>,
    tenant: Option<&str>,
) -> Result<(PathBuf, Option<String>), CliError> {
    update_selected(args, |ctx| {
        if let Some(u) = url {
            ctx.control_plane_url = Some(u.to_string());
        }
        if let Some(k) = key {
            ctx.control_plane_key = Some(k.to_string());
        }
        if let Some(t) = tenant {
            ctx.control_plane_tenant = Some(t.to_string());
        }
    })
}

/// Pins a freshly acquired channel, preserving every other field of the
/// context (api key, tenant/bucket id). Since this writes the selected
/// context, `listen --acquire --alias <name>` gives each context its own
/// channel inside one shared file.
pub fn save_notifier_channel(
    args: &HashMap<String, String>,
    channel_id: &str,
    token: &str,
    notifier_base_url: &str,
) -> Result<(PathBuf, Option<String>), CliError> {
    update_selected(args, |ctx| {
        ctx.notifier_channel = Some(NotifierChannel {
            channel_id: channel_id.to_string(),
            token: token.to_string(),
            notifier_base_url: notifier_base_url.to_string(),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(json: &str) -> ContextFile {
        serde_json::from_str(json).expect("test fixture parses")
    }

    fn ctx(key: &str) -> FileConfig {
        FileConfig {
            api_key: Some(key.to_string()),
            ..FileConfig::default()
        }
    }

    #[test]
    fn legacy_flat_file_is_the_unnamed_context() {
        let file = parse(
            r#"{"api_key":"bk_old","base_url":"http://x","tenant_id":null,"bucket_id":"b1",
                "notifier_channel":{"channel_id":"c","token":"t","notifier_base_url":"http://n"}}"#,
        );
        let none = Selector::default();
        let (name, selected) = file.select(&none).unwrap();
        assert_eq!(name, None);
        assert_eq!(selected.api_key.as_deref(), Some("bk_old"));
        assert_eq!(selected.bucket_id.as_deref(), Some("b1"));
        assert!(selected.notifier_channel.is_some());
        assert!(file.contexts.is_empty());
    }

    #[test]
    fn precedence_is_alias_then_current_then_unnamed() {
        let mut file = ContextFile {
            unnamed: ctx("bk_unnamed"),
            ..ContextFile::default()
        };
        file.contexts.insert("staging".into(), ctx("bk_staging"));
        file.contexts.insert("prod".into(), ctx("bk_prod"));

        let none = Selector::default();
        assert_eq!(file.select(&none).unwrap().1.api_key.as_deref(), Some("bk_unnamed"));
        file.current_context = Some("prod".into());
        assert_eq!(file.select(&none).unwrap().1.api_key.as_deref(), Some("bk_prod"));
        assert_eq!(file.select(&Selector::flag("staging")).unwrap().1.api_key.as_deref(), Some("bk_staging"));
        // An empty current_context counts as unset, like every other empty field.
        file.current_context = Some(String::new());
        assert_eq!(file.select(&none).unwrap().0, None);
    }

    fn sel(flag: Option<&str>, env: Option<&str>) -> Selector {
        Selector {
            flag: flag.map(str::to_string),
            env: env.map(str::to_string),
            ..Selector::default()
        }
    }

    #[test]
    fn env_alias_sits_between_the_flag_and_current_context() {
        let mut file = ContextFile {
            unnamed: ctx("bk_unnamed"),
            current_context: Some("prod".into()),
            ..ContextFile::default()
        };
        file.contexts.insert("staging".into(), ctx("bk_staging"));
        file.contexts.insert("prod".into(), ctx("bk_prod"));
        file.contexts.insert("dev".into(), ctx("bk_dev"));

        // The variable beats the file's current_context...
        assert_eq!(file.select(&sel(None, Some("staging"))).unwrap().0, Some("staging"));
        // ...and the flag beats the variable.
        assert_eq!(file.select(&sel(Some("dev"), Some("staging"))).unwrap().0, Some("dev"));
        // Empty means unset, for the variable and the flag alike.
        assert_eq!(file.select(&sel(Some(""), Some(""))).unwrap().0, Some("prod"));
        file.current_context = None;
        assert_eq!(file.select(&sel(None, Some(""))).unwrap().0, None);
        // Writes follow the same rule.
        assert_eq!(file.select_mut(&sel(None, Some("staging"))).unwrap().0.as_deref(), Some("staging"));
    }

    /// A lookup over a fixed set of variables, standing in for the process
    /// environment.
    fn env_of(vars: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |name| vars.iter().find(|(k, _)| *k == name).map(|(_, v)| v.to_string())
    }

    #[test]
    fn the_alias_variable_is_read_under_both_names() {
        assert_eq!(
            alias_from(env_of(&[("BUCKETTE_ALIAS", "staging")])),
            Some(("BUCKETTE_ALIAS", "staging".to_string()))
        );
        // The pre-rebrand name still works on its own.
        assert_eq!(
            alias_from(env_of(&[("BUDGETZ_ALIAS", "staging")])), // rebrand:keep
            Some(("BUDGETZ_ALIAS", "staging".to_string())) // rebrand:keep
        );
        assert_eq!(alias_from(env_of(&[])), None);
        assert_eq!(alias_from(env_of(&[("BUCKETTE_ALIAS", ""), ("BUDGETZ_ALIAS", "")])), None); // rebrand:keep
    }

    #[test]
    fn the_new_alias_variable_wins_over_the_old_one() {
        assert_eq!(
            alias_from(env_of(&[("BUDGETZ_ALIAS", "old"), ("BUCKETTE_ALIAS", "new")])), // rebrand:keep
            Some(("BUCKETTE_ALIAS", "new".to_string()))
        );
        // Empty is unset, so an empty new variable does not mask the old one.
        assert_eq!(
            alias_from(env_of(&[("BUCKETTE_ALIAS", ""), ("BUDGETZ_ALIAS", "old")])), // rebrand:keep
            Some(("BUDGETZ_ALIAS", "old".to_string())) // rebrand:keep
        );
    }

    #[test]
    fn the_selector_names_the_variable_it_was_read_from() {
        assert_eq!(sel(None, Some("staging")).env_name(), "BUCKETTE_ALIAS");
        let legacy = Selector { env_var: Some(LEGACY_ALIAS_ENV), ..sel(None, Some("staging")) };
        assert_eq!(legacy.env_name(), "BUDGETZ_ALIAS"); // rebrand:keep
    }

    #[test]
    fn an_unknown_env_alias_errors_and_is_never_created() {
        let mut file = ContextFile {
            unnamed: ctx("bk_unnamed"),
            current_context: Some("prod".into()),
            ..ContextFile::default()
        };
        file.contexts.insert("prod".into(), ctx("bk_prod"));
        let err = file.select(&sel(None, Some("prdo"))).unwrap_err().to_string();
        assert!(err.contains("BUCKETTE_ALIAS") && err.contains("prdo"), "{err}");
        // Read from the old variable, the error names the old variable:
        // that is the one the user has to go and fix.
        let legacy = Selector { env_var: Some(LEGACY_ALIAS_ENV), ..sel(None, Some("prdo")) };
        let err = file.select(&legacy).unwrap_err().to_string();
        assert!(err.contains("the BUDGETZ_ALIAS environment variable"), "{err}"); // rebrand:keep
        assert!(!err.contains("BUCKETTE_ALIAS"), "{err}");
        // Not a fall-through to current_context, and not a new context on write.
        assert!(file.select_mut(&sel(None, Some("prdo"))).is_err());
        assert!(!file.contexts.contains_key("prdo"));
    }

    #[test]
    fn unknown_alias_is_an_error_not_a_fallthrough() {
        let mut file = ContextFile {
            unnamed: ctx("bk_unnamed"),
            ..ContextFile::default()
        };
        file.contexts.insert("prod".into(), ctx("bk_prod"));
        let err = file.select(&Selector::flag("prdo")).unwrap_err().to_string();
        assert!(err.contains("prdo") && err.contains("prod"), "{err}");

        file.current_context = Some("gone".into());
        assert!(file.select(&Selector::default()).is_err());
        // Writes refuse a dangling current_context too, rather than recreating it.
        assert!(file.select_mut(&Selector::default()).is_err());
    }

    #[test]
    fn writes_land_in_the_selected_context_only() {
        let mut file = ContextFile {
            unnamed: ctx("bk_unnamed"),
            ..ContextFile::default()
        };
        // An explicit alias that doesn't exist yet is created...
        let (name, target) = file.select_mut(&Selector::flag("a")).unwrap();
        assert_eq!(name.as_deref(), Some("a"));
        target.bucket_id = Some("ba".into());
        // ...and a second one is independent of it: one channel per context.
        file.select_mut(&Selector::flag("b")).unwrap().1.bucket_id = Some("bb".into());
        assert_eq!(file.contexts["a"].bucket_id.as_deref(), Some("ba"));
        assert_eq!(file.contexts["b"].bucket_id.as_deref(), Some("bb"));
        assert_eq!(file.unnamed.bucket_id, None);

        file.current_context = Some("b".into());
        file.select_mut(&Selector::default()).unwrap().1.bucket_id = Some("bb2".into());
        assert_eq!(file.contexts["b"].bucket_id.as_deref(), Some("bb2"));
        assert_eq!(file.unnamed.bucket_id, None);
    }

    #[test]
    fn round_trips_and_keeps_legacy_files_flat() {
        let legacy = ContextFile {
            unnamed: ctx("bk_old"),
            ..ContextFile::default()
        };
        let out: serde_json::Value = serde_json::to_value(&legacy).unwrap();
        assert_eq!(out, serde_json::json!({ "api_key": "bk_old" }));

        let mut named = ContextFile::default();
        named.contexts.insert("prod".into(), ctx("bk_prod"));
        named.current_context = Some("prod".into());
        let out = serde_json::to_string(&named).unwrap();
        let back: ContextFile = serde_json::from_str(&out).unwrap();
        assert!(back.unnamed.is_empty());
        assert_eq!(back.select(&Selector::default()).unwrap().1.api_key.as_deref(), Some("bk_prod"));
    }

    /// The race this file's locking exists to close: N threads each pinning
    /// a notifier channel into their *own* named context of one shared file
    /// concurrently. Before `with_lock`, each was an unlocked read-modify-
    /// write of the whole file, so a losing thread's channel silently
    /// vanished; now every one of them must land.
    #[test]
    fn concurrent_writers_to_different_contexts_all_land() {
        let path = std::env::temp_dir().join(format!(
            "budgetz-cli-lock-test-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let n = 12;
        let handles: Vec<_> = (0..n)
            .map(|i| {
                let path = path.clone();
                std::thread::spawn(move || {
                    let mut args = HashMap::new();
                    args.insert("path".to_string(), path.to_string_lossy().to_string());
                    args.insert("alias".to_string(), format!("t{i}"));
                    save_notifier_channel(&args, &format!("chan{i}"), &format!("tok{i}"), "http://localhost:8095")
                        .unwrap();
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }

        let file = load(&path).expect("file written by the threads above");
        assert_eq!(file.contexts.len(), n, "every thread's context must survive: {:?}", file.contexts.keys().collect::<Vec<_>>());
        for i in 0..n {
            let ctx = file.contexts.get(&format!("t{i}")).unwrap_or_else(|| panic!("context t{i} missing"));
            let channel = ctx.notifier_channel.as_ref().unwrap_or_else(|| panic!("context t{i} has no channel pinned"));
            assert_eq!(channel.channel_id, format!("chan{i}"));
        }

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(sibling_path(&path, ".lock"));
    }

    /// A scratch home directory, removed by the caller.
    fn scratch_home(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "buckette-cli-home-test-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn touch(path: &std::path::Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "{}").unwrap();
    }

    // The rename must not strand an existing install: a config written under
    // the old name is still found, and still the one written to.
    #[test]
    fn old_home_config_is_still_read_and_written() {
        let home = scratch_home("old");
        let old = home.join(".config/budgetz/context.json");
        touch(&old);
        assert_eq!(first_existing(&home, &HOME_CONFIG_PATHS), Some(old.clone()));
        assert_eq!(default_path_in(&home), old);
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn new_home_config_wins_over_the_old_one() {
        let home = scratch_home("both");
        let old = home.join(".config/budgetz/context.json");
        let new = home.join(".config/buckette/context.json");
        touch(&old);
        touch(&new);
        assert_eq!(first_existing(&home, &HOME_CONFIG_PATHS), Some(new.clone()));
        assert_eq!(default_path_in(&home), new);
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_fresh_install_writes_the_new_name() {
        let home = scratch_home("fresh");
        assert_eq!(first_existing(&home, &HOME_CONFIG_PATHS), None);
        assert_eq!(default_path_in(&home), home.join(".config/buckette/context.json"));
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn old_sibling_config_name_is_still_found() {
        let dir = scratch_home("sibling");
        touch(&dir.join("budgetz-cli.json")); // rebrand:keep
        assert_eq!(first_existing(&dir, &SIBLING_CONFIG_NAMES), Some(dir.join("budgetz-cli.json"))); // rebrand:keep
        touch(&dir.join("buckette-cli.json"));
        assert_eq!(first_existing(&dir, &SIBLING_CONFIG_NAMES), Some(dir.join("buckette-cli.json")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn slug_follows_the_name_the_binary_was_invoked_under() {
        assert_eq!(crate::describe::slug_for("buckette-cli"), "buckette");
        assert_eq!(crate::describe::slug_for("budgetz-cli"), "budgetz"); // rebrand:keep
        assert_eq!(crate::describe::slug_for(""), "buckette");
    }
}
