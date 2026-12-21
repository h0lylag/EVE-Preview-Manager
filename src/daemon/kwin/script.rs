//! Generating the QML script and loading it into KWin.

use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use tracing::{debug, info, warn};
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

    #[zbus(name = "isScriptLoaded")]
    fn is_script_loaded(&self, plugin_name: &str) -> zbus::Result<bool>;

    #[zbus(name = "unloadScript")]
    fn unload_script(&self, plugin_name: &str) -> zbus::Result<bool>;

    #[zbus(name = "start")]
    fn start(&self) -> zbus::Result<()>;
}

/// Fill the QML template for a daemon reachable at `service`.
pub(super) fn render(service: &str, script_name: &str) -> String {
    // JSON string literals are valid QML/JavaScript string literals, escapes included.
    let quote = |value: &str| serde_json::to_string(value).expect("string serializes to JSON");
    QML_TEMPLATE
        .replace("@EPM_SERVICE@", &quote(service))
        .replace("@EPM_PATH@", &quote(OBJECT_PATH))
        .replace("@EPM_INTERFACE@", &quote(INTERFACE))
        .replace("@SCRIPT_NAME@", &quote(script_name))
        .replace("@PREVIEW_TITLE@", &quote(PREVIEW_TITLE))
        .replace("@PROTOCOL@", &PROTOCOL_VERSION.to_string())
}

/// Loads, reloads and unloads this daemon's script.
pub(super) struct ScriptLoader {
    scripting: ScriptingProxy<'static>,
    /// Daemon unique bus name baked into the script.
    service: String,
    /// KWin plugin name; per process, because nothing prevents two daemons.
    name: String,
    /// `$XDG_RUNTIME_DIR/eve-preview-manager/kwin`.
    base: PathBuf,
    /// Directory of the currently loaded file, if any.
    current: Option<PathBuf>,
    generation: u32,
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
            name: format!("eve-preview-manager-{}", std::process::id()),
            base,
            current: None,
            generation: 0,
        })
    }

    /// Write a fresh copy of the script and load it, replacing any copy already loaded.
    pub async fn load(&mut self) -> Result<()> {
        self.unload().await;
        remove_stale_dirs(&self.base);

        // KWin caches QML by path, so every load gets a new directory.
        self.generation += 1;
        let dir = self
            .base
            .join(format!("{}-{}", std::process::id(), self.generation));
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .with_context(|| format!("cannot create {}", dir.display()))?;
        let path = dir.join("main.qml");
        std::fs::write(&path, render(&self.service, &self.name))
            .with_context(|| format!("cannot write {}", path.display()))?;
        self.current = Some(dir);

        let path_str = path
            .to_str()
            .with_context(|| format!("script path is not UTF-8: {}", path.display()))?;
        let id = self
            .scripting
            .load_declarative_script(path_str, &self.name)
            .await
            .context("KWin refused loadDeclarativeScript")?;
        if id < 0 {
            bail!("KWin could not load {} (id {id})", path.display());
        }
        self.scripting
            .start()
            .await
            .context("KWin refused to start scripts")?;
        info!(script = %self.name, id, path = %path.display(), "Loaded KWin script");
        Ok(())
    }

    /// Unload the script if KWin has it, and remove its file. Best effort.
    pub async fn unload(&mut self) {
        match self.scripting.is_script_loaded(&self.name).await {
            Ok(true) => match self.scripting.unload_script(&self.name).await {
                Ok(true) => info!(script = %self.name, "Unloaded KWin script"),
                Ok(false) => warn!(script = %self.name, "KWin did not unload the script"),
                Err(error) => warn!(error = %error, "Failed to unload KWin script"),
            },
            Ok(false) => {}
            // KWin may be gone (exit or restart); its scripts went with it.
            Err(error) => debug!(error = %error, "Could not ask KWin about the script"),
        }
        if let Some(dir) = self.current.take()
            && let Err(error) = std::fs::remove_dir_all(&dir)
        {
            debug!(error = %error, dir = %dir.display(), "Failed to remove script directory");
        }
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
        let qml = render(":1.42", "eve-preview-manager-7");
        assert!(!qml.contains("@EPM_"), "unfilled placeholder in:\n{qml}");
        assert!(!qml.contains("@SCRIPT_NAME@"));
        assert!(!qml.contains("@PREVIEW_TITLE@"));
        assert!(!qml.contains("@PROTOCOL@"));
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
        let qml = render("a\"b\\c", "n");
        assert!(qml.contains(r#"epmService: "a\"b\\c""#));
    }
}
