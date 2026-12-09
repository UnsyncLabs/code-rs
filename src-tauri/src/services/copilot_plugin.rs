//! Optional GitHub Copilot plugin.
//!
//! code-rs does not ship Copilot: the extension's source (`extensions/copilot`) is MIT, but its
//! runtime dependencies (`@github/copilot`, `@vscode/copilot-api`) are proprietary. When the user
//! asks for it, this service builds the extension on their machine instead:
//!
//! 1. downloads `copilot-source.zip` (the MIT source only) from this version's GitHub release and
//!    verifies its signature with the updater key;
//! 2. installs its npm dependencies and builds it with the user's own Node.js and npm, so the
//!    proprietary packages come straight from npm to the user;
//! 3. packages it with `vsce` and extracts it into the extensions folder like any other extension.
//!
//! The build folder (about 1.5 GB with `node_modules` and the package store) is deleted afterwards.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tauri::ipc::Channel;
use tauri::{AppHandle, Manager, Runtime};

/// Minimum Node.js version: `engines.node` of the Copilot extension.
const MIN_NODE: (u32, u32) = (22, 14);
/// Same pnpm as the repository (`packageManager` in extensions/copilot/package.json).
const PNPM: &str = "pnpm@12.16.0";
const SOURCE_ASSET: &str = "copilot-source.zip";
const RELEASE_DOWNLOAD: &str = "https://github.com/UnsyncLabs/code-rs/releases/download";
const MAX_SOURCE_BYTES: u64 = 64 * 1024 * 1024;
/// Lines of build output kept for the error message.
const OUTPUT_TAIL: usize = 25;

static BUSY: AtomicBool = AtomicBool::new(false);
static CANCEL: AtomicBool = AtomicBool::new(false);

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CopilotInstallRequest {
    /// `codeRs.copilot.nodePath`: a Node.js executable or the folder that contains it.
    pub node_path: Option<String>,
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CopilotProgress {
    /// `download`, `install`, `build`, `package` or `extract`.
    pub step: &'static str,
    /// Last line printed by the current step, if any.
    pub detail: Option<String>,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CopilotInstallResult {
    /// Installed extension folder, to register with the workbench.
    pub path: String,
    pub version: String,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeInfo {
    pub node: String,
    pub version: String,
}

/// Finds a Node.js (with npm next to it) that can build the extension.
#[tauri::command]
pub fn copilot_plugin_find_node(node_path: Option<String>) -> Result<NodeInfo, String> {
    let (node, version) = find_node(node_path.as_deref())?;
    Ok(NodeInfo {
        node: node.to_string_lossy().into_owned(),
        version,
    })
}

#[tauri::command]
pub fn copilot_plugin_cancel() {
    CANCEL.store(true, Ordering::SeqCst);
}

#[tauri::command]
pub async fn copilot_plugin_install<R: Runtime>(
    app: AppHandle<R>,
    request: CopilotInstallRequest,
    on_progress: Channel<CopilotProgress>,
) -> Result<CopilotInstallResult, String> {
    if BUSY.swap(true, Ordering::SeqCst) {
        return Err("Copilot is already being installed".into());
    }
    CANCEL.store(false, Ordering::SeqCst);
    let result = tauri::async_runtime::spawn_blocking(move || install(&app, request, &on_progress))
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r);
    BUSY.store(false, Ordering::SeqCst);
    result
}

fn install<R: Runtime>(
    app: &AppHandle<R>,
    request: CopilotInstallRequest,
    progress: &Channel<CopilotProgress>,
) -> Result<CopilotInstallResult, String> {
    let (node, _) = find_node(request.node_path.as_deref())?;
    let data = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let work = data.join("copilot-build");
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).map_err(|e| e.to_string())?;
    let log_path = app
        .path()
        .app_log_dir()
        .map_err(|e| e.to_string())?
        .join("copilot-build.log");
    if let Some(dir) = log_path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let log = Arc::new(Mutex::new(
        std::fs::File::create(&log_path).map_err(|e| e.to_string())?,
    ));

    let result = (|| -> Result<CopilotInstallResult, String> {
        let send = |step: &'static str, detail: Option<String>| {
            let _ = progress.send(CopilotProgress { step, detail });
        };

        send("download", None);
        let zip = source_archive(app)?;
        let source = work.join("source");
        extract_zip(&zip, &source)?;
        check_cancel()?;

        let runner = Runner {
            node: &node,
            cwd: &source,
            log: &log,
            progress,
        };
        let store = work.join("pnpm-store");
        let store = store.to_string_lossy();
        runner.run(
            "install",
            npx(&node),
            &[
                "--yes",
                PNPM,
                "install",
                "--frozen-lockfile",
                "--store-dir",
                &store,
            ],
        )?;
        runner.run("build", node.clone(), &[".esbuild.mts"])?;
        let vsix = work.join("copilot.vsix");
        runner.run(
            "package",
            node.clone(),
            &[
                "node_modules/@vscode/vsce/vsce",
                "package",
                "--out",
                &vsix.to_string_lossy(),
            ],
        )?;

        send("extract", None);
        let manifest: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(source.join("package.json")).map_err(|e| e.to_string())?,
        )
        .map_err(|e| format!("package.json: {e}"))?;
        let version = manifest["version"].as_str().unwrap_or("0.0.0").to_string();
        let bytes = std::fs::read(&vsix).map_err(|e| format!("copilot.vsix: {e}"))?;
        let target = super::extension_install::extensions_dir(app)?
            .join(format!("github.copilot-chat-{version}"));
        let _ = std::fs::remove_dir_all(&target);
        super::extension_install::extract_extension_folder(&bytes, &target)?;
        Ok(CopilotInstallResult {
            path: target.to_string_lossy().into_owned(),
            version,
        })
    })();

    if let Err(e) = &result {
        let _ = writeln!(log.lock().unwrap(), "\nFAILED: {e}");
    }
    let _ = std::fs::remove_dir_all(&work);
    result.map_err(|e| format!("{e}\n\nFull log: {}", log_path.display()))
}

/// The source archive: `CODE_RS_COPILOT_SOURCE` (a local zip, for development), or this
/// version's release asset, verified with the updater's public key.
fn source_archive<R: Runtime>(app: &AppHandle<R>) -> Result<Vec<u8>, String> {
    if let Ok(path) = std::env::var("CODE_RS_COPILOT_SOURCE") {
        log::warn!("copilot: using the unsigned local source {path} (CODE_RS_COPILOT_SOURCE)");
        return std::fs::read(&path).map_err(|e| format!("{path}: {e}"));
    }
    let version = app.package_info().version.to_string();
    let url = format!("{RELEASE_DOWNLOAD}/v{version}/{SOURCE_ASSET}");
    let zip = download(&url, MAX_SOURCE_BYTES).map_err(|e| {
        format!("{e}\n(Releases made before the optional Copilot existed have no {SOURCE_ASSET}.)")
    })?;
    let signature = download(&format!("{url}.sig"), 64 * 1024)?;
    let pubkey = app
        .config()
        .plugins
        .0
        .get("updater")
        .and_then(|u| u.get("pubkey"))
        .and_then(|k| k.as_str())
        .ok_or("no updater public key in tauri.conf.json")?;
    verify_signature(&zip, &String::from_utf8_lossy(&signature), pubkey)?;
    Ok(zip)
}

/// Same scheme as tauri-plugin-updater: base64 of a minisign public key and signature.
fn verify_signature(data: &[u8], signature: &str, pubkey: &str) -> Result<(), String> {
    use base64::Engine as _;
    let decode = |s: &str| -> Result<String, String> {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(s.trim())
            .map_err(|e| e.to_string())?;
        String::from_utf8(bytes).map_err(|e| e.to_string())
    };
    let key = minisign_verify::PublicKey::decode(&decode(pubkey)?)
        .map_err(|e| format!("public key: {e}"))?;
    let signature = minisign_verify::Signature::decode(&decode(signature)?)
        .map_err(|e| format!("signature: {e}"))?;
    key.verify(data, &signature, true)
        .map_err(|_| "the Copilot source package has an invalid signature".to_string())
}

fn download(url: &str, max: u64) -> Result<Vec<u8>, String> {
    let response = ureq::get(url)
        .header("User-Agent", "code-rs")
        .call()
        .map_err(|e| format!("download of {url} failed: {e}"))?;
    let mut bytes = Vec::new();
    response
        .into_body()
        .into_reader()
        .take(max + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("download of {url} failed: {e}"))?;
    if bytes.len() as u64 > max {
        return Err(format!("{url} is too large"));
    }
    Ok(bytes)
}

/// Extracts a `git archive --format=zip` of the extension folder.
fn extract_zip(bytes: &[u8], dest: &Path) -> Result<(), String> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))
        .map_err(|e| format!("invalid source archive: {e}"))?;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| e.to_string())?;
        // `enclosed_name` rejects absolute paths and `..`.
        let Some(name) = entry.enclosed_name() else {
            continue;
        };
        let out = dest.join(name);
        if entry.is_dir() {
            std::fs::create_dir_all(&out).map_err(|e| e.to_string())?;
            continue;
        }
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let mut file = std::fs::File::create(&out).map_err(|e| e.to_string())?;
        std::io::copy(&mut entry, &mut file).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        if let Some(mode) = entry.unix_mode() {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(&out, std::fs::Permissions::from_mode(mode & 0o755));
        }
    }
    if !dest.join("package.json").is_file() {
        return Err("invalid source archive: no package.json".into());
    }
    Ok(())
}

struct Runner<'a> {
    node: &'a Path,
    cwd: &'a Path,
    log: &'a Arc<Mutex<std::fs::File>>,
    progress: &'a Channel<CopilotProgress>,
}

impl Runner<'_> {
    /// Runs one build step with the chosen Node first on `PATH`, streaming its output.
    fn run(&self, step: &'static str, program: PathBuf, args: &[&str]) -> Result<(), String> {
        check_cancel()?;
        let _ = self.progress.send(CopilotProgress { step, detail: None });
        let node_dir = self.node.parent().unwrap_or(Path::new("."));
        let path = std::env::join_paths(std::iter::once(node_dir.to_path_buf()).chain(
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
        ))
        .map_err(|e| e.to_string())?;
        let mut command = if cfg!(windows) && program.extension().is_some_and(|e| e == "cmd") {
            let mut c = Command::new("cmd");
            c.arg("/d").arg("/s").arg("/c").arg(&program);
            c
        } else {
            Command::new(&program)
        };
        command
            .args(args)
            .current_dir(self.cwd)
            .env("PATH", path)
            .env("CI", "1")
            .env("PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD", "1")
            .env_remove("BUILD_SOURCEVERSION")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let _ = writeln!(
            self.log.lock().unwrap(),
            "\n$ {} {}",
            program.display(),
            args.join(" ")
        );
        let mut child = command
            .spawn()
            .map_err(|e| format!("could not run {}: {e}", program.display()))?;

        let tail = Arc::new(Mutex::new(std::collections::VecDeque::<String>::new()));
        let readers: Vec<_> = [
            child
                .stdout
                .take()
                .map(|s| Box::new(s) as Box<dyn Read + Send>),
            child
                .stderr
                .take()
                .map(|s| Box::new(s) as Box<dyn Read + Send>),
        ]
        .into_iter()
        .flatten()
        .map(|stream| {
            let (log, tail, progress) = (
                Arc::clone(self.log),
                Arc::clone(&tail),
                self.progress.clone(),
            );
            std::thread::spawn(move || {
                for line in BufReader::new(stream).lines().map_while(Result::ok) {
                    let _ = writeln!(log.lock().unwrap(), "{line}");
                    let clean = strip_ansi(&line);
                    if clean.trim().is_empty() {
                        continue;
                    }
                    let _ = progress.send(CopilotProgress {
                        step,
                        detail: Some(clean.trim().chars().take(120).collect()),
                    });
                    let mut tail = tail.lock().unwrap();
                    if tail.len() == OUTPUT_TAIL {
                        tail.pop_front();
                    }
                    tail.push_back(clean);
                }
            })
        })
        .collect();

        let status = loop {
            if CANCEL.load(Ordering::SeqCst) {
                let _ = child.kill();
                let _ = child.wait();
                return Err("cancelled".into());
            }
            match child.try_wait().map_err(|e| e.to_string())? {
                Some(status) => break status,
                None => std::thread::sleep(std::time::Duration::from_millis(200)),
            }
        };
        for reader in readers {
            let _ = reader.join();
        }
        if status.success() {
            return Ok(());
        }
        let tail: Vec<String> = tail.lock().unwrap().iter().cloned().collect();
        Err(format!(
            "step \"{step}\" failed ({status}):\n{}",
            tail.join("\n")
        ))
    }
}

fn check_cancel() -> Result<(), String> {
    if CANCEL.load(Ordering::SeqCst) {
        Err("cancelled".into())
    } else {
        Ok(())
    }
}

fn strip_ansi(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            continue;
        }
        if c != '\r' {
            out.push(c);
        }
    }
    out
}

fn node_name() -> &'static str {
    if cfg!(windows) {
        "node.exe"
    } else {
        "node"
    }
}

/// `npx` next to the chosen `node` (npm ships both).
fn npx(node: &Path) -> PathBuf {
    node.with_file_name(if cfg!(windows) { "npx.cmd" } else { "npx" })
}

/// The configured Node.js, or the first suitable one on `PATH` or in the usual install
/// folders (desktop launchers often start apps without the shell's `PATH`).
fn find_node(configured: Option<&str>) -> Result<(PathBuf, String), String> {
    if let Some(configured) = configured.map(str::trim).filter(|s| !s.is_empty()) {
        let path = PathBuf::from(configured);
        let node = if path.is_dir() {
            path.join(node_name())
        } else {
            path
        };
        return check_node(&node).map(|v| (node.clone(), v));
    }
    let mut problems = Vec::new();
    for node in node_candidates() {
        match check_node(&node) {
            Ok(version) => return Ok((node, version)),
            Err(e) => problems.push(e),
        }
    }
    let mut message = format!(
        "Building Copilot needs Node.js {}.{} or newer with npm. Install it from https://nodejs.org, or set codeRs.copilot.nodePath.",
        MIN_NODE.0, MIN_NODE.1
    );
    if !problems.is_empty() {
        message.push_str("\n\n");
        message.push_str(&problems.join("\n"));
    }
    Err(message)
}

fn check_node(node: &Path) -> Result<String, String> {
    if !node.is_file() {
        return Err(format!("{}: not found", node.display()));
    }
    if !npx(node).is_file() {
        return Err(format!(
            "{}: npm/npx is not installed next to it",
            node.display()
        ));
    }
    let mut command = Command::new(node);
    command.arg("--version").stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        command.creation_flags(0x0800_0000);
    }
    let output = command
        .output()
        .map_err(|e| format!("{}: {e}", node.display()))?;
    let version = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let mut parts = version
        .trim_start_matches('v')
        .split('.')
        .map(|p| p.parse::<u32>().unwrap_or(0));
    let (major, minor) = (parts.next().unwrap_or(0), parts.next().unwrap_or(0));
    if (major, minor) < MIN_NODE {
        return Err(format!(
            "{}: {version} is too old (needs {}.{}+)",
            node.display(),
            MIN_NODE.0,
            MIN_NODE.1
        ));
    }
    Ok(version)
}

fn node_candidates() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    if let Some(home) = dirs::home_dir() {
        for rel in [
            ".volta/bin",
            ".local/share/mise/shims",
            ".asdf/shims",
            ".local/share/fnm/aliases/default/bin",
            ".local/bin",
        ] {
            dirs.push(home.join(rel));
        }
        // nvm: newest installed version first.
        if let Ok(entries) = std::fs::read_dir(home.join(".nvm/versions/node")) {
            let mut versions: Vec<PathBuf> =
                entries.flatten().map(|e| e.path().join("bin")).collect();
            versions.sort();
            dirs.extend(versions.into_iter().rev());
        }
    }
    if cfg!(windows) {
        if let Some(pf) = std::env::var_os("ProgramFiles") {
            dirs.push(PathBuf::from(pf).join("nodejs"));
        }
    } else {
        dirs.extend(["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"].map(PathBuf::from));
    }
    let mut seen = std::collections::HashSet::new();
    dirs.into_iter()
        .map(|d| d.join(node_name()))
        .filter(|p| seen.insert(p.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_terminal_colors() {
        assert_eq!(strip_ansi("\u{1b}[32m✓\u{1b}[0m done\r"), "✓ done");
    }

    /// A throwaway key, and `tauri signer sign` of `b"code-rs copilot source"` with it.
    const TEST_PUBKEY: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IDZCNjBBRURBMjQ1RDhBQTAKUldTZ2lsMGsycTVnYXpnUmR5SmJLaThDMlhpckcxY1ZzTGsyczdDUGZNWU1iRHlMWmgvWnpCa0kK";
    const TEST_SIGNATURE: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZSBmcm9tIHRhdXJpIHNlY3JldCBrZXkKUlVTZ2lsMGsycTVnYS90b0EyZ3FuZXNsSG1rbUNLaU5sdjl3b1JBR0hMR0ZYZ1VnSE81MGFZd3d5djhsVmJXSDk0SDI5eU9pZWFiUVJKdUxGTVRDWkJrQjhGRm1DT1ptcUFvPQp0cnVzdGVkIGNvbW1lbnQ6IHRpbWVzdGFtcDoxNzk2Nzc2NTkzCWZpbGU6ZGF0YS5iaW4KWXVwN1JSY0cvODFvNUR3NUNneGV2YVQ3QXVkMzVyTDh5TjlnTDl1Q3NibHV0ejFjYTFqZnVVNDdsdkwzUnBlamIxTHY3RHdqZ0U2YVRIbC9mdHlBQ2c9PQo=";

    #[test]
    fn verifies_a_tauri_signer_signature() {
        assert_eq!(
            verify_signature(b"code-rs copilot source", TEST_SIGNATURE, TEST_PUBKEY),
            Ok(())
        );
        assert!(verify_signature(b"code-rs copilot sourcE", TEST_SIGNATURE, TEST_PUBKEY).is_err());
    }

    #[test]
    fn rejects_a_bad_signature() {
        // The updater key of tauri.conf.json and a signature of other data.
        let pubkey = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IEY4MzQwREFENTZFM0ZFMTQKUldRVS91TldyUTAwK0RwUldsbVc0aDZpNi81UDJKL2VIRGpyQ09zaXgxMVArNDNOMkdMNzB5V1EK";
        assert!(verify_signature(b"data", "bm90IGEgc2lnbmF0dXJl", pubkey).is_err());
    }
}
