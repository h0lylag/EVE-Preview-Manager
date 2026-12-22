//! Generating the QML script and loading it into KWin.

use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use tracing::{debug, info};
use zbus::{Connection, proxy};

use super::bridge::{INTERFACE, OBJECT_PATH};
use super::model::PREVIEW_TITLE;
use super::protocol::PROTOCOL_VERSION;

const QML_TEMPLATE: &str = include_str!("epm.qml");

/// KWin's scripting interface (`src/scripting/scripting.h`). Its methods are camelCase.
#[proxy(
    interface = "org.kde.kwin.Scripting",
    default_service = "org.kde.KWin",
    default_path = "/Scripting"
)]
trait Scripting {
    #[zbus(name = "loadDeclarativeScript")]
    fn load_declarative_script(&self, file_path: &str, plugin_name: &str) -> zbus::Result<i32>;

    // No reply: a hung KWin must not delay cleanup, and nothing depends on the answer.
    #[zbus(name = "unloadScript", no_reply)]
    fn unload_script(&self, plugin_name: &str) -> zbus::Result<()>;

    #[zbus(name = "start")]
    fn start(&self) -> zbus::Result<()>;
}

/// Fill the QML template for load number `generation` of a daemon reachable at `service`.
fn render(service: &str, script_name: &str, generation: u32) -> String {
    // JSON string literals are valid QML/JavaScript string literals, escapes included.
    let quote = |value: &str| serde_json::to_string(value).expect("string serializes to JSON");
    QML_TEMPLATE
        .replace("@EPM_SERVICE@", &quote(service))
        .replace("@EPM_PATH@", &quote(OBJECT_PATH))
        .replace("@EPM_INTERFACE@", &quote(INTERFACE))
        .replace("@SCRIPT_NAME@", &quote(script_name))
        .replace("@PREVIEW_TITLE@", &quote(PREVIEW_TITLE))
        .replace("@PROTOCOL@", &PROTOCOL_VERSION.to_string())
        .replace("@GENERATION@", &generation.to_string())
}

/// Loads, reloads and unloads this daemon's script.
pub(super) struct ScriptLoader {
    scripting: ScriptingProxy<'static>,
    /// Daemon unique bus name baked into the script.
    service: String,
    /// `$XDG_RUNTIME_DIR/eve-preview-manager/kwin`.
    base: PathBuf,
    /// What to clean up: the last script handed to KWin, whether or not it answered.
    current: Option<LoadedScript>,
}

struct LoadedScript {
    /// KWin plugin name, unique per process and load. KWin finishes an unload later, so a
    /// reused name can make it reject the new script or unload it in place of the old one.
    name: String,
    /// Directory of the script file.
    dir: PathBuf,
}

impl ScriptLoader {
    pub async fn new(conn: &Connection, service: String) -> Result<Self> {
        let scripting = ScriptingProxy::new(conn)
            .await
            .context("cannot create a proxy for KWin's scripting interface")?;
        let base = dirs::runtime_dir()
            .context("XDG_RUNTIME_DIR is not set")?
            .join("eve-preview-manager")
            .join("kwin");
        Ok(Self {
            scripting,
            service,
            base,
            current: None,
        })
    }

    /// Write a fresh copy of the script and load it, replacing any copy already loaded.
    /// Every load needs a new `generation`.
    ///
    /// Dropping the future is safe: `unload` still cleans up what KWin was asked to load.
    pub async fn load(&mut self, generation: u32) -> Result<()> {
        self.unload().await;
        remove_stale_dirs(&self.base);

        // KWin caches QML by path, so every load gets a new directory.
        let instance = format!("{}-{generation}", std::process::id());
        let name = format!("eve-preview-manager-{instance}");
        let dir = self.base.join(instance);
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .with_context(|| format!("cannot create {}", dir.display()))?;
        let path = dir.join("main.qml");
        // Recorded before KWin is asked, because a load that times out can still go through.
        self.current = Some(LoadedScript {
            name: name.clone(),
            dir,
        });
        std::fs::write(&path, render(&self.service, &name, generation))
            .with_context(|| format!("cannot write {}", path.display()))?;

        let path_str = path
            .to_str()
            .with_context(|| format!("script path is not UTF-8: {}", path.display()))?;
        let id = self
            .scripting
            .load_declarative_script(path_str, &name)
            .await
            .context("KWin refused loadDeclarativeScript")?;
        if id < 0 {
            bail!("KWin could not load {} (id {id})", path.display());
        }
        self.scripting
            .start()
            .await
            .context("KWin refused to start scripts")?;
        info!(script = %name, id, path = %path.display(), "Loaded KWin script");
        Ok(())
    }

    /// Ask KWin to unload the last script, and remove its file. Best effort, and never waits
    /// for KWin: it handles calls in order, so even a load it has not answered yet is undone.
    pub async fn unload(&mut self) {
        let Some(LoadedScript { name, dir }) = &self.current else {
            return;
        };
        match self.scripting.unload_script(name).await {
            Ok(()) => info!(script = %name, "Unloading KWin script"),
            // The bus is gone; the script stops itself once it notices.
            Err(error) => debug!(error = %error, "Could not ask KWin to unload the script"),
        }
        if let Err(error) = std::fs::remove_dir_all(dir) {
            debug!(error = %error, dir = %dir.display(), "Failed to remove script directory");
        }
        self.current = None;
    }
}

/// Remove script directories left by daemons that no longer run (`<pid>-<generation>`).
fn remove_stale_dirs(base: &Path) {
    let Ok(entries) = std::fs::read_dir(base) else {
        return;
    };
    for entry in entries.map_while(Result::ok) {
        let name = entry.file_name();
        let Some(pid) = name
            .to_str()
            .and_then(|name| name.split_once('-'))
            .and_then(|(pid, _)| pid.parse::<u32>().ok())
        else {
            continue;
        };
        if pid != std::process::id() && !Path::new(&format!("/proc/{pid}")).exists() {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_fills_every_placeholder() {
        let qml = render(":1.42", "eve-preview-manager-7-3", 3);
        assert!(!qml.contains("@EPM_"), "unfilled placeholder in:\n{qml}");
        assert!(!qml.contains("@SCRIPT_NAME@"));
        assert!(!qml.contains("@PREVIEW_TITLE@"));
        assert!(!qml.contains("@PROTOCOL@"));
        assert!(!qml.contains("@GENERATION@"));
        assert!(qml.contains(r#"readonly property string scriptName: "eve-preview-manager-7-3""#));
        assert!(qml.contains("readonly property int generation: 3"));
        assert!(qml.contains(r#"readonly property string epmService: ":1.42""#));
        assert!(qml.contains(&format!(
            "readonly property string epmPath: \"{OBJECT_PATH}\""
        )));
        assert!(qml.contains(&format!(
            "readonly property int protocol: {PROTOCOL_VERSION}"
        )));
    }

    #[test]
    fn render_escapes_strings() {
        let qml = render("a\"b\\c", "n", 1);
        assert!(qml.contains(r#"epmService: "a\"b\\c""#));
    }
}
