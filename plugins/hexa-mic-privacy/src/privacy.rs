use crate::audio::{Control, Input, Inputs, Snapshot};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MicState {
    Unknown,
    Enabled,
    Muted,
    Mixed,
    Error,
}
impl MicState {
    pub fn ha_enabled(self) -> Option<bool> {
        match self {
            Self::Enabled | Self::Mixed => Some(true),
            Self::Muted => Some(false),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub struct MicReading {
    pub state: MicState,
    pub capture_active: bool,
}

#[derive(Default, Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
struct Saved {
    locked: bool,
    manual_mute: bool,
    original: BTreeMap<String, Snapshot>,
    manual: BTreeMap<String, Snapshot>,
}
pub struct Privacy {
    path: PathBuf,
    saved: Saved,
    dirty: bool,
}
impl Privacy {
    pub fn load(path: &Path) -> Result<Self> {
        let saved = match fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .context("Invalid saved microphone state; do not delete it without reviewing it")?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Saved::default(),
            Err(e) => return Err(e.into()),
        };
        Ok(Self {
            path: path.into(),
            saved,
            dirty: false,
        })
    }
    pub fn locked(&self) -> bool {
        self.saved.locked
    }
    pub fn manual_mute(&self) -> bool {
        self.saved.manual_mute
    }
    fn flush(&mut self) -> Result<()> {
        if !self.dirty {
            return Ok(());
        }
        crate::atomic_file::replace(&self.path, &serde_json::to_vec(&self.saved)?)?;
        self.dirty = false;
        Ok(())
    }
    pub fn set_lock(&mut self, lock: bool) {
        if self.saved.locked != lock {
            self.saved.locked = lock;
            self.dirty = true;
        }
    }
    pub fn enter_manual_mode(&mut self) {
        self.set_lock(false);
        self.preserve_manual_snapshots();
    }

    fn preserve_manual_snapshots(&mut self) {
        if !self.saved.original.is_empty() {
            for (id, original) in std::mem::take(&mut self.saved.original) {
                self.saved.manual.entry(id).or_insert(original);
            }
            self.dirty = true;
        }
    }
    fn remember(&mut self, id: &str, s: &Snapshot, privacy: bool) {
        let map = if privacy {
            &mut self.saved.original
        } else {
            &mut self.saved.manual
        };
        if !privacy || !map.contains_key(id) {
            map.insert(id.into(), s.clone());
            self.dirty = true;
        }
    }
    fn same_control(a: &Control, b: &Control) -> bool {
        a.selector == b.selector && a.element == b.element && a.mute_flag == b.mute_flag
    }

    fn same_layout(current: &[Control], expected: &[Control]) -> bool {
        current.len() == expected.len()
            && expected
                .iter()
                .all(|c| current.iter().any(|x| Self::same_control(x, c)))
    }

    fn apply(d: &dyn Input, current: Snapshot, desired: &[Control]) -> Result<Snapshot> {
        anyhow::ensure!(
            Self::same_layout(&current, desired),
            "Input control layout changed"
        );
        let mut wrote = false;
        let mut mute_error = None;
        let all_muted = desired.iter().all(Control::muted);
        for c in desired {
            if !current.iter().any(|x| {
                Self::same_control(x, c)
                    && x.muted() == c.muted()
                    && (x.value - c.value).abs() < 0.0001
            }) {
                match d.write(c) {
                    Ok(()) => wrote = true,
                    Err(error) if all_muted => {
                        mute_error.get_or_insert(error);
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        if let Some(error) = mute_error {
            return Err(error);
        }
        let after = if wrote { d.read()? } else { current };
        anyhow::ensure!(
            Self::same_layout(&after, desired),
            "Input control layout changed"
        );
        anyhow::ensure!(
            desired
                .iter()
                .all(|c| after.iter().any(|x| Self::same_control(x, c)
                    && if c.muted() {
                        x.muted()
                    } else {
                        !x.muted() && (x.value - c.value).abs() < 0.01
                    })),
            "Audio readback did not match"
        );
        Ok(after)
    }

    fn read(d: &dyn Input) -> Result<Snapshot> {
        let current = d.read()?;
        anyhow::ensure!(!current.is_empty(), "No controllable input channels");
        Ok(current)
    }

    pub fn observe(inputs: &Inputs) -> Result<MicState> {
        let result = inputs
            .devices
            .iter()
            .try_fold((false, false), |(enabled, muted), d| {
                let current = Self::read(d.as_ref())?;
                Ok::<_, anyhow::Error>((
                    enabled || current.iter().any(|c| !c.muted()),
                    muted || current.iter().any(Control::muted),
                ))
            });
        let (enabled, muted) = inputs.check(result)?;
        Ok(Self::mic_state(enabled, muted))
    }
    pub fn tick_inputs(
        &mut self,
        inputs: &Inputs,
        command: Option<bool>,
        allow_restore: bool,
    ) -> Result<MicReading> {
        inputs.check(self.tick(&inputs.devices, command, allow_restore))
    }

    pub fn tick_microphone(
        &mut self,
        inputs: &Inputs,
        command: Option<bool>,
        allow_restore: bool,
    ) -> Result<MicReading> {
        let manual_mute = match command {
            Some(false) => true,
            Some(true) if allow_restore && !self.locked() => false,
            _ => self.saved.manual_mute,
        };
        if manual_mute != self.saved.manual_mute {
            self.saved.manual_mute = manual_mute;
            self.dirty = true;
        }
        self.tick_inputs(inputs, command, allow_restore)
    }

    fn tick(
        &mut self,
        devices: &[Box<dyn Input>],
        command: Option<bool>,
        allow_restore: bool,
    ) -> Result<MicReading> {
        let mut errors = Vec::new();
        let muting = !self.locked() && command == Some(false);
        let manual_hold = self.saved.manual_mute;
        if manual_hold || muting {
            // Manual mute supersedes automatic restoration, including for
            // devices that are absent now and return later.
            self.preserve_manual_snapshots();
        }
        let mut any_enabled = false;
        let mut any_muted = false;
        let mut capture_active = false;
        for d in devices {
            let result = (|| -> Result<(bool, bool)> {
                let id = d.id();
                let current = Self::read(d.as_ref())?;
                let original = self.saved.original.get(id);
                let hold = manual_hold || self.locked() || (original.is_some() && !allow_restore);
                let after = if hold || muting {
                    if manual_hold {
                        if !self.saved.manual.contains_key(id) && current.iter().any(|c| !c.muted())
                        {
                            self.remember(id, &current, false);
                        }
                    } else if self.locked() {
                        self.remember(id, &current, true);
                    } else if muting && current.iter().any(|c| !c.muted()) {
                        self.remember(id, &current, false);
                    }
                    // Save before touching the microphone; still attempt mute if storage fails.
                    if let Err(e) = self.flush() {
                        errors.push(format!("Could not persist snapshot: {e:#}"));
                    }
                    if current.iter().any(|c| !c.muted()) {
                        let desired: Snapshot = current.iter().map(|c| c.target(true)).collect();
                        Self::apply(d.as_ref(), current, &desired)?
                    } else {
                        current
                    }
                } else if command == Some(true) && allow_restore {
                    let desired: Snapshot = current
                        .iter()
                        .map(|c| {
                            let saved = self
                                .saved
                                .manual
                                .get(id)
                                .into_iter()
                                .chain(original)
                                .flatten()
                                .find(|x| Self::same_control(x, c) && !x.muted());
                            saved.unwrap_or(c).target(false)
                        })
                        .collect();
                    let after = Self::apply(d.as_ref(), current, &desired)?;
                    self.dirty |= self.saved.original.remove(id).is_some();
                    self.dirty |= self.saved.manual.remove(id).is_some();
                    after
                } else if let Some(original) = original {
                    let after = if Self::same_layout(&current, original) {
                        Self::apply(d.as_ref(), current, original)?
                    } else if original.iter().any(|c| !c.muted()) {
                        let desired: Snapshot = current
                            .iter()
                            .map(|c| {
                                original
                                    .iter()
                                    .find(|x| Self::same_control(x, c))
                                    .cloned()
                                    .unwrap_or_else(|| c.target(false))
                            })
                            .collect();
                        Self::apply(d.as_ref(), current, &desired)?
                    } else {
                        current
                    };
                    self.saved.original.remove(id);
                    self.dirty = true;
                    after
                } else {
                    current
                };
                let enabled = after.iter().any(|c| !c.muted());
                anyhow::ensure!(
                    !hold || !enabled,
                    "An input remains enabled while mute is enforced"
                );
                Ok((enabled, after.iter().any(|c| c.muted())))
            })();
            match result {
                Ok((enabled, muted)) => {
                    any_enabled |= enabled;
                    any_muted |= muted;
                    capture_active |= enabled
                        && d.capture_clients()
                            .is_some_and(|clients| !clients.is_empty());
                }
                Err(e) => errors.push(format!("{}: {e:#}", d.id())),
            }
        }
        if let Err(e) = self.flush() {
            errors.push(format!("Could not save state: {e:#}"));
        }
        anyhow::ensure!(errors.is_empty(), "{}", errors.join("; "));
        Ok(MicReading {
            state: Self::mic_state(any_enabled, any_muted),
            capture_active,
        })
    }

    fn mic_state(enabled: bool, muted: bool) -> MicState {
        match (enabled, muted) {
            (true, true) => MicState::Mixed,
            (true, false) => MicState::Enabled,
            (false, true) => MicState::Muted,
            (false, false) => MicState::Unknown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::Control;
    use std::{cell::RefCell, rc::Rc};
    struct Fake {
        id: String,
        state: Rc<RefCell<Snapshot>>,
        writes: Rc<RefCell<Vec<f32>>>,
        capture_active: bool,
    }
    impl Input for Fake {
        fn id(&self) -> &str {
            &self.id
        }
        fn capture_clients(&self) -> Option<&[Option<String>]> {
            Some(if self.capture_active { &[None] } else { &[] })
        }
        fn read(&self) -> Result<Snapshot> {
            Ok(self.state.borrow().clone())
        }
        fn write(&self, c: &Control) -> Result<()> {
            self.writes.borrow_mut().push(c.value);
            self.state.borrow_mut()[0] = c.clone();
            Ok(())
        }
    }

    #[test]
    fn manual_microphone_mute_survives_new_inputs_and_restart() -> Result<()> {
        let folder = std::env::temp_dir().join(format!("hexa-agent-latch-{}", std::process::id()));
        fs::create_dir(&folder)?;
        let result = (|| -> Result<()> {
            let path = folder.join("state.json");
            let mut privacy = Privacy::load(&path)?;
            let mut inputs = Inputs::default();
            privacy.tick_microphone(&inputs, Some(false), true)?;
            let state = Rc::new(RefCell::new(vec![Control {
                selector: 1,
                element: 0,
                value: 0.4,
                mute_flag: false,
            }]));
            inputs.add(Ok(Some(Fake {
                id: "headset".into(),
                state: state.clone(),
                writes: Default::default(),
                capture_active: true,
            })));

            let mut privacy = Privacy::load(&path)?;
            let reading = privacy.tick_microphone(&inputs, None, true)?;
            assert_eq!(reading.state, MicState::Muted);
            assert!(!reading.capture_active);

            // An OS input reset and an unauthorized unmute cannot release manual mute.
            state.borrow_mut()[0].value = 0.8;
            privacy.set_lock(true);
            assert_eq!(
                privacy.tick_microphone(&inputs, Some(true), false)?.state,
                MicState::Muted
            );
            privacy.set_lock(false);
            assert_eq!(
                privacy.tick_microphone(&inputs, None, true)?.state,
                MicState::Muted
            );

            assert_eq!(
                privacy.tick_microphone(&inputs, Some(true), true)?.state,
                MicState::Enabled
            );
            assert_eq!(state.borrow()[0].value, 0.4);
            let mut privacy = Privacy::load(&path)?;
            assert_eq!(
                privacy.tick_microphone(&inputs, None, true)?.state,
                MicState::Enabled
            );
            Ok(())
        })();
        fs::remove_dir_all(folder)?;
        result
    }

    #[test]
    fn release_restores_reconnected_input_with_changed_controls() -> Result<()> {
        let folder =
            std::env::temp_dir().join(format!("hexa-agent-reconnect-{}", std::process::id()));
        fs::create_dir(&folder)?;
        let result = (|| -> Result<()> {
            let mut privacy = Privacy::load(&folder.join("state.json"))?;
            let control = Control {
                selector: 1,
                element: 0,
                value: 0.4,
                mute_flag: false,
            };
            let state = Rc::new(RefCell::new(vec![control.clone()]));
            let already_muted = Rc::new(RefCell::new(vec![Control {
                selector: 1,
                element: 0,
                value: 1.0,
                mute_flag: true,
            }]));
            let devices: Vec<Box<dyn Input>> = vec![
                Box::new(Fake {
                    id: "headset".into(),
                    state: state.clone(),
                    writes: Default::default(),
                    capture_active: true,
                }),
                Box::new(Fake {
                    id: "muted-mic".into(),
                    state: already_muted.clone(),
                    writes: Default::default(),
                    capture_active: false,
                }),
            ];

            privacy.set_lock(true);
            assert_eq!(privacy.tick(&devices, None, false)?.state, MicState::Muted);
            *state.borrow_mut() = vec![Control {
                selector: 2,
                value: 1.0,
                mute_flag: true,
                ..control
            }];
            *already_muted.borrow_mut() = vec![Control {
                selector: 3,
                element: 0,
                value: 1.0,
                mute_flag: true,
            }];
            privacy.set_lock(false);
            // Still held muted while door state is unconfirmed.
            assert_eq!(privacy.tick(&devices, None, false)?.state, MicState::Muted);
            // Once door is confirmed closed, previously-unmuted input auto-restores
            // even if its control layout changed; previously-muted input stays muted.
            assert_eq!(privacy.tick(&devices, None, true)?.state, MicState::Mixed);
            assert!(!state.borrow()[0].muted());
            assert!(already_muted.borrow()[0].muted());
            Ok(())
        })();
        fs::remove_dir_all(folder)?;
        result
    }
    #[test]
    fn availability_mapping() {
        assert_eq!(MicState::Enabled.ha_enabled(), Some(true));
        assert_eq!(MicState::Mixed.ha_enabled(), Some(true));
        assert_eq!(MicState::Muted.ha_enabled(), Some(false));
        assert_eq!(MicState::Unknown.ha_enabled(), None);
        assert_eq!(MicState::Error.ha_enabled(), None);
    }
    #[test]
    fn enumeration_error_still_mutes_other_inputs() -> Result<()> {
        let folder =
            std::env::temp_dir().join(format!("hexa-agent-enumeration-{}", std::process::id()));
        fs::create_dir(&folder)?;
        let result = (|| -> Result<()> {
            let state = Rc::new(RefCell::new(vec![Control {
                selector: 0,
                element: 0,
                value: 0.0,
                mute_flag: true,
            }]));
            let mut inputs = Inputs::default();
            inputs.add(Err::<Option<Fake>, _>(anyhow::anyhow!(
                "Device disappeared"
            )));
            inputs.add(Ok(Some(Fake {
                id: "healthy".into(),
                state: state.clone(),
                writes: Default::default(),
                capture_active: false,
            })));
            let mut privacy = Privacy::load(&folder.join("state.json"))?;
            privacy.set_lock(true);
            let err = privacy.tick_inputs(&inputs, None, false).unwrap_err();
            assert!(err.to_string().contains("Device disappeared"));
            assert!(state.borrow()[0].muted());
            Ok(())
        })();
        fs::remove_dir_all(folder)?;
        result
    }
    #[test]
    fn lock_restore_restart_and_new_device() -> Result<()> {
        let folder = std::env::temp_dir().join(format!("hexa-agent-test-{}", std::process::id()));
        fs::create_dir_all(&folder)?;
        let path = folder.join("state.json");
        let _ = fs::remove_file(&path);
        let a = Rc::new(RefCell::new(vec![Control {
            selector: 1,
            element: 0,
            value: 0.42,
            mute_flag: false,
        }]));
        let b = Rc::new(RefCell::new(vec![Control {
            selector: 0,
            element: 0,
            value: 1.0,
            mute_flag: true,
        }]));
        let mut devices: Vec<Box<dyn Input>> = vec![Box::new(Fake {
            id: "a".into(),
            state: a.clone(),
            writes: Default::default(),
            capture_active: false,
        })];
        let mut p = Privacy::load(&path)?;
        assert_eq!(p.tick(&[], None, true)?.state, MicState::Unknown);
        p.set_lock(true);
        assert_eq!(p.tick(&devices, None, true)?.state, MicState::Muted);
        assert_eq!(a.borrow()[0].value, 0.0);
        a.borrow_mut()[0].value = 0.9;
        assert_eq!(p.tick(&devices, Some(true), true)?.state, MicState::Muted);
        devices.push(Box::new(Fake {
            id: "b".into(),
            state: b.clone(),
            writes: Default::default(),
            capture_active: true,
        }));
        assert_eq!(p.tick(&devices, None, true)?.state, MicState::Muted);
        drop(p);
        let mut p = Privacy::load(&path)?;
        assert!(p.locked());
        assert_eq!(p.tick(&devices, None, true)?.state, MicState::Muted);
        p.set_lock(false);
        assert_eq!(p.tick(&devices, None, false)?.state, MicState::Muted);
        let mixed = p.tick(&devices, None, true)?;
        assert_eq!(mixed.state, MicState::Mixed);
        assert!(!mixed.capture_active);
        assert_eq!(a.borrow()[0].value, 0.42);
        assert_eq!(b.borrow()[0].value, 1.0);
        let muted = p.tick(&devices, Some(false), true)?;
        assert_eq!(muted.state, MicState::Muted);
        assert!(!muted.capture_active);
        let enabled = p.tick(&devices, Some(true), true)?;
        assert_eq!(enabled.state, MicState::Enabled);
        assert!(enabled.capture_active);
        assert_eq!(a.borrow()[0].value, 0.42);
        fs::remove_dir_all(folder)?;
        Ok(())
    }

    #[test]
    fn manual_mute_overrides_pending_restore_through_restart() -> Result<()> {
        let folder = std::env::temp_dir().join(format!("hexa-agent-manual-{}", std::process::id()));
        fs::create_dir(&folder)?;
        let result = (|| -> Result<()> {
            let path = folder.join("state.json");
            let writes = Rc::new(RefCell::new(Vec::new()));
            let state = Rc::new(RefCell::new(vec![Control {
                selector: 1,
                element: 0,
                value: 0.4,
                mute_flag: false,
            }]));
            let devices: Vec<Box<dyn Input>> = vec![Box::new(Fake {
                id: "a".into(),
                state: state.clone(),
                writes: writes.clone(),
                capture_active: false,
            })];
            let mut p = Privacy::load(&path)?;
            p.set_lock(true);
            assert_eq!(p.tick(&devices, None, false)?.state, MicState::Muted);
            p.set_lock(false);
            assert_eq!(p.tick(&[], Some(false), false)?.state, MicState::Unknown);
            let mut p = Privacy::load(&path)?;
            assert_eq!(p.tick(&devices, None, true)?.state, MicState::Muted);
            assert_eq!(*writes.borrow(), vec![0.0]);
            assert_eq!(p.tick(&devices, Some(true), true)?.state, MicState::Enabled);
            assert_eq!(*writes.borrow(), vec![0.0, 0.4]);
            Ok(())
        })();
        fs::remove_dir_all(folder)?;
        result
    }

    #[test]
    fn switching_to_manual_preserves_mute_until_explicit_unmute() -> Result<()> {
        let folder = std::env::temp_dir().join(format!("hexa-agent-mode-{}", std::process::id()));
        fs::create_dir(&folder)?;
        let result = (|| -> Result<()> {
            let path = folder.join("state.json");
            let state = Rc::new(RefCell::new(vec![Control {
                selector: 1,
                element: 0,
                value: 0.4,
                mute_flag: false,
            }]));
            let devices: Vec<Box<dyn Input>> = vec![Box::new(Fake {
                id: "a".into(),
                state: state.clone(),
                writes: Default::default(),
                capture_active: false,
            })];
            let mut privacy = Privacy::load(&path)?;
            privacy.set_lock(true);
            assert_eq!(privacy.tick(&devices, None, false)?.state, MicState::Muted);

            privacy.enter_manual_mode();
            assert!(!privacy.locked());
            assert_eq!(privacy.tick(&devices, None, true)?.state, MicState::Muted);
            let mut privacy = Privacy::load(&path)?;
            assert!(!privacy.locked());
            assert_eq!(
                privacy.tick(&devices, Some(true), true)?.state,
                MicState::Enabled
            );
            assert_eq!(state.borrow()[0].value, 0.4);
            Ok(())
        })();
        fs::remove_dir_all(folder)?;
        result
    }

    #[test]
    fn storage_failure_still_mutes_and_retries_snapshot() -> Result<()> {
        let folder =
            std::env::temp_dir().join(format!("hexa-agent-storage-{}", std::process::id()));
        fs::create_dir(&folder)?;
        let result = (|| -> Result<()> {
            let path = folder.join("state.json");
            let state = Rc::new(RefCell::new(vec![Control {
                selector: 1,
                element: 0,
                value: 0.00005,
                mute_flag: false,
            }]));
            let devices: Vec<Box<dyn Input>> = vec![Box::new(Fake {
                id: "a".into(),
                state: state.clone(),
                writes: Default::default(),
                capture_active: false,
            })];
            let mut p = Privacy::load(&path)?;
            fs::create_dir(&path)?;
            p.set_lock(true);
            assert!(p.tick(&devices, None, false).is_err());
            assert!(state.borrow()[0].muted());
            assert_eq!(fs::read_dir(&folder)?.count(), 1);
            fs::remove_dir(&path)?;
            assert_eq!(p.tick(&devices, None, false)?.state, MicState::Muted);
            let mut p = Privacy::load(&path)?;
            p.set_lock(false);
            assert_eq!(p.tick(&devices, None, true)?.state, MicState::Enabled);
            assert_eq!(state.borrow()[0].value, 0.00005);
            Ok(())
        })();
        fs::remove_dir_all(folder)?;
        result
    }
}
