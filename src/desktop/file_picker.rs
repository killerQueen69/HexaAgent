//! Minimal cross-platform native file/folder picker.
//! - Windows & Linux: uses `rfd` on a background worker thread.
//! - macOS: uses `/usr/bin/osascript -l JavaScript` (`chooseFile` / `chooseFolder`) in a
//!   short-lived child process so `com.apple.appkit.xpc.openAndSavePanelService` and
//!   `QuickLookUIService` exit immediately on close AND no second `HexaAgent` app appears.
use crate::plugins::protocol::PickerKind;
use std::path::PathBuf;

#[cfg(not(target_os = "macos"))]
pub fn pick_paths(kind: PickerKind, initial: Option<&str>) -> Vec<PathBuf> {
    let mut dialog = rfd::FileDialog::new();
    if let Some(dir) = initial.filter(|s| !s.is_empty()) {
        let p = PathBuf::from(dir);
        let dir_path = if p.is_dir() {
            Some(p)
        } else {
            p.parent().map(PathBuf::from).filter(|d| d.is_dir())
        };
        if let Some(d) = dir_path {
            dialog = dialog.set_directory(d);
        }
    }
    match kind {
        PickerKind::Files => dialog.pick_files().unwrap_or_default(),
        PickerKind::Folder => dialog.pick_folder().into_iter().collect(),
    }
}

/// Run the native picker without blocking the `tao` event loop.
pub fn spawn_picker<F>(kind: PickerKind, initial: Option<String>, on_done: F)
where
    F: FnOnce(Vec<PathBuf>) + Send + 'static,
{
    #[cfg(target_os = "macos")]
    {
        use std::process::{Command, Stdio};
        use std::sync::atomic::{AtomicBool, Ordering};

        static PICKER_ACTIVE: AtomicBool = AtomicBool::new(false);
        if PICKER_ACTIVE.swap(true, Ordering::AcqRel) {
            return;
        }
        if std::thread::Builder::new()
            .name("file-picker".into())
            .spawn(move || {
                let paths = pick_paths_macos(kind, initial.as_deref());
                PICKER_ACTIVE.store(false, Ordering::Release);
                on_done(paths);
            })
            .is_err()
        {
            PICKER_ACTIVE.store(false, Ordering::Release);
        }

        fn pick_paths_macos(kind: PickerKind, initial: Option<&str>) -> Vec<PathBuf> {
            let init_dir = initial
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .and_then(|p| {
                    if p.is_dir() {
                        Some(p)
                    } else {
                        p.parent().map(PathBuf::from).filter(|d| d.is_dir())
                    }
                });
            let mode = match kind {
                PickerKind::Files => "files",
                PickerKind::Folder => "folder",
            };
            // JXA StandardAdditions `chooseFile` / `chooseFolder` runs inside `/usr/bin/osascript`
            // (no Automation prompt, no second HexaAgent Dock icon, XPC services exit on return).
            const JXA: &str = r#"
function run(argv) {
  const mode = argv[0];
  const init = argv.length > 1 ? argv[1] : "";
  const app = Application.currentApplication();
  app.includeStandardAdditions = true;
  const opts = {};
  if (init.length > 0) {
    opts.defaultLocation = Path(init);
  }
  try {
    if (mode === "folder") {
      const p = app.chooseFolder(opts);
      return JSON.stringify([p.toString()]);
    }
    opts.multipleSelectionsAllowed = true;
    const list = app.chooseFile(opts);
    const arr = Array.isArray(list) ? list : [list];
    return JSON.stringify(arr.map(p => p.toString()));
  } catch (e) {
    return "[]";
  }
}
"#;
            let mut cmd = Command::new("/usr/bin/osascript");
            cmd.args(["-l", "JavaScript", "-e", JXA, "--", mode])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            if let Some(dir) = init_dir {
                cmd.arg(dir);
            }
            let Ok(output) = cmd.output() else {
                return Vec::new();
            };
            if !output.status.success() {
                return Vec::new();
            }
            serde_json::from_slice::<Vec<String>>(&output.stdout)
                .unwrap_or_default()
                .into_iter()
                .map(PathBuf::from)
                .collect()
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = std::thread::Builder::new()
            .name("file-picker".into())
            .spawn(move || {
                let paths = pick_paths(kind, initial.as_deref());
                on_done(paths);
            });
    }
}
