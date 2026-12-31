use serde::{Deserialize, Serialize};
use std::{collections::HashMap, sync::mpsc, thread};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Target {
    App {
        app: String,
        name: String,
    },
    Window {
        app: String,
        name: String,
        title: String,
    },
    Display {
        id: String,
        name: String,
    },
}

pub enum DoorFocus {
    Open { target: Target, restore: bool },
    Closed,
    Reset,
}

#[cfg_attr(target_os = "linux", path = "focus_target/linux.rs")]
#[cfg_attr(target_os = "macos", path = "focus_target/macos.rs")]
#[cfg_attr(windows, path = "focus_target/windows.rs")]
mod platform;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Kind {
    App,
    Window,
    Display,
}

impl Target {
    pub(super) fn label(&self) -> &str {
        match self {
            Self::App { name, .. } | Self::Display { name, .. } => name,
            Self::Window { title, .. } => title,
        }
    }

    pub(super) fn detail(&self) -> &str {
        match self {
            Self::App { .. } => "Application",
            Self::Window { name, .. } => name,
            Self::Display { .. } => "Display - focus its front window",
        }
    }

    pub(super) fn kind(&self) -> Kind {
        match self {
            Self::App { .. } => Kind::App,
            Self::Window { .. } => Kind::Window,
            Self::Display { .. } => Kind::Display,
        }
    }
}

pub(super) fn targets() -> anyhow::Result<Vec<Target>> {
    let mut targets = platform::targets()?;
    let mut window_counts = HashMap::new();
    for target in &targets {
        if let Target::Window { app, title, .. } = target {
            *window_counts
                .entry((app.clone(), title.clone()))
                .or_insert(0) += 1;
        }
    }
    targets.retain(|target| match target {
        Target::Window { app, title, .. } => window_counts[&(app.clone(), title.clone())] == 1,
        _ => true,
    });
    targets.sort_by_cached_key(|target| {
        (
            target.kind(),
            target.label().to_lowercase(),
            target.detail().to_lowercase(),
        )
    });
    targets.dedup();
    Ok(targets)
}

fn apply<P>(
    event: DoorFocus,
    original: &mut Option<P>,
    capture: impl FnOnce() -> Option<P>,
    activate: impl FnOnce(&Target) -> anyhow::Result<()>,
    restore: impl FnOnce(&P) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    match event {
        DoorFocus::Open {
            target,
            restore: should_restore,
        } => {
            let previous = if should_restore {
                let captured = original.take().or_else(capture);
                if captured.is_none() {
                    eprintln!("Door desktop switch: could not identify previous window to restore");
                }
                captured
            } else {
                *original = None;
                None
            };
            activate(&target)?;
            *original = previous;
        }
        DoorFocus::Closed => {
            if let Some(previous) = original.take() {
                restore(&previous)?;
            }
        }
        DoorFocus::Reset => *original = None,
    }
    Ok(())
}

pub fn worker() -> impl FnMut(DoorFocus) {
    // Lazy-spawn the desktop focus thread on first `DoorFocus::Open` so idle sessions pay zero
    // thread/stack overhead when focus-on-open is unused.
    let mut tx: Option<mpsc::Sender<DoorFocus>> = None;
    move |event| {
        if tx.is_none() {
            if !matches!(event, DoorFocus::Open { .. }) {
                return;
            }
            let (sender, receiver) = mpsc::channel();
            match thread::Builder::new()
                .name("desktop-focus".into())
                .stack_size(128 * 1024)
                .spawn(move || {
                    let mut original = None;
                    for event in receiver {
                        if let Err(error) = apply(
                            event,
                            &mut original,
                            platform::capture,
                            platform::activate,
                            platform::restore,
                        ) {
                            eprintln!("Door desktop switch failed: {error:#}");
                        }
                    }
                }) {
                Ok(_) => tx = Some(sender),
                Err(error) => {
                    eprintln!("Could not start desktop focus worker: {error}");
                    return;
                }
            }
        }
        if let Some(sender) = &tx {
            let _ = sender.send(event);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn returns_once_after_a_successful_switch_with_restore_enabled() -> anyhow::Result<()> {
        let app = |name: &str| Target::App {
            app: name.into(),
            name: name.into(),
        };
        let source = "original-window".to_owned();
        let target = app("target");
        for (restore, reset, fails) in [
            (true, false, false),
            (false, false, false),
            (true, true, false),
            (true, false, true),
        ] {
            let mut previous = None;
            let result = apply(
                DoorFocus::Open {
                    target: target.clone(),
                    restore,
                },
                &mut previous,
                || {
                    assert!(restore);
                    Some(source.clone())
                },
                |app| {
                    assert_eq!(app, &target);
                    anyhow::ensure!(!fails, "Window manager refused the switch");
                    Ok(())
                },
                |_| unreachable!(),
            );
            assert_eq!(result.is_err(), fails);
            if reset {
                apply(
                    DoorFocus::Reset,
                    &mut previous,
                    || unreachable!(),
                    |_| unreachable!(),
                    |_| unreachable!(),
                )?;
            }
            let mut returned = Vec::new();
            for _ in 0..2 {
                apply(
                    DoorFocus::Closed,
                    &mut previous,
                    || unreachable!(),
                    |_| unreachable!(),
                    |prev| {
                        returned.push(prev.clone());
                        Ok(())
                    },
                )?;
            }
            let expected = if restore && !reset && !fails {
                vec![source.clone()]
            } else {
                vec![]
            };
            assert_eq!(returned, expected);
        }
        Ok(())
    }
}
