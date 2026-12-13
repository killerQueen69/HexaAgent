//! Page row builders and status summaries for the setup/settings dialog.
use super::super::commands_dialog::{command_kind_label, command_summary};
use super::super::dialog_canvas::{BadgeTone, MessageTone};
use super::super::focus_target::Target;
use super::super::indicator::{TrayItem, ha_label};
use super::super::mqtt_dialog::Group;
use super::super::notifications::{NotificationCategory, NotificationPreferences};
use super::plugin_page::tone_to_badge;
use super::{
    Action, Buttons, COMMANDS_PER_PAGE, NotificationState, OptionButton, Page, Row,
    SHORTCUTS_PER_PAGE, TARGETS_PER_PAGE, View,
};
use crate::{
    agent::MqttStatus, mqtt_config::ExposurePreset, plugins::PluginState, privacy::MicState,
};
use std::borrow::Cow;

impl View {
    pub(super) fn status_badges(&self) -> [(&'static str, &'static str, BadgeTone); 4] {
        let mic = if self.failed {
            ("Mic", "Stopped", BadgeTone::Error)
        } else {
            match self.status.as_ref() {
                None => ("Mic", "Checking", BadgeTone::Muted),
                Some(s) => match s.mic {
                    MicState::Muted => ("Mic", "Muted", BadgeTone::Warning),
                    MicState::Mixed => ("Mic", "Partial", BadgeTone::Warning),
                    MicState::Error => ("Mic", "Error", BadgeTone::Error),
                    MicState::Unknown => ("Mic", "None", BadgeTone::Muted),
                    MicState::Enabled if s.capture_active => ("Mic", "In use", BadgeTone::Accent),
                    MicState::Enabled => ("Mic", "On", BadgeTone::Success),
                },
            }
        };
        let ha = if !self.ha_configured {
            ("HA", "Off", BadgeTone::Muted)
        } else if self.status.as_ref().is_some_and(|s| s.ha_offline) {
            ("HA", "Offline", BadgeTone::Error)
        } else {
            use crate::home_assistant::HaStatus;
            match self.status.as_ref().map(|s| s.ha) {
                Some(HaStatus::Connected) => ("HA", "Connected", BadgeTone::Success),
                Some(HaStatus::Offline) => ("HA", "Offline", BadgeTone::Error),
                Some(HaStatus::AuthenticationFailed) => ("HA", "Auth error", BadgeTone::Error),
                Some(HaStatus::Connecting) => ("HA", "Connecting", BadgeTone::Accent),
                _ if self.ha_check == Some(true) => ("HA", "Ready", BadgeTone::Success),
                _ if self.ha_check == Some(false) => ("HA", "Failed", BadgeTone::Error),
                _ => ("HA", "Saved", BadgeTone::Muted),
            }
        };
        let mqtt = if self.failed {
            ("MQTT", "Stopped", BadgeTone::Error)
        } else {
            match self.status.as_ref().map(|s| s.mqtt) {
                None | Some(MqttStatus::NotConfigured) => ("MQTT", "Off", BadgeTone::Muted),
                Some(MqttStatus::Connecting) => ("MQTT", "Connecting", BadgeTone::Accent),
                Some(MqttStatus::Connected) => ("MQTT", "Connected", BadgeTone::Success),
                Some(
                    MqttStatus::Unreachable
                    | MqttStatus::ConnectionFailed
                    | MqttStatus::SubscriptionFailed,
                ) => ("MQTT", "Error", BadgeTone::Error),
            }
        };
        let door = if !self.door_enabled {
            ("Door", "Off", BadgeTone::Muted)
        } else if let Some(s) = &self.status {
            if s.locked {
                ("Door", "Locked", BadgeTone::Warning)
            } else if s.ha_offline {
                ("Door", "Paused", BadgeTone::Error)
            } else if !s.fresh {
                ("Door", "Syncing", BadgeTone::Accent)
            } else {
                ("Door", "Ready", BadgeTone::Success)
            }
        } else {
            ("Door", "On", BadgeTone::Success)
        };
        [mic, ha, mqtt, door]
    }

    pub(super) fn header_action(&self) -> Option<OptionButton> {
        if self.failed {
            return Some(("Open log", Action::OpenLog));
        }
        let status = self.status.as_ref()?;
        if status.mic == MicState::Muted {
            status
                .can_unmute()
                .then_some(("Unmute mic", Action::SetMicrophone(true)))
        } else if matches!(status.mic, MicState::Enabled | MicState::Mixed) && !status.locked {
            Some(("Mute mic", Action::SetMicrophone(false)))
        } else {
            None
        }
    }

    fn door_buttons(&self) -> Buttons {
        if self.failed {
            return Vec::new();
        }
        let enabled = self.door_enabled;
        let selected = self.door_sensor.is_some();
        let choose = if !self.ha_configured {
            ("Connect Home Assistant", Action::EditHa)
        } else if selected {
            ("Change door", Action::EditProtection)
        } else {
            ("Choose door", Action::EditProtection)
        };
        if enabled || (selected && self.ha_configured) {
            vec![
                choose,
                (toggle_label(enabled), Action::SetDoorProtection(!enabled)),
            ]
        } else {
            vec![choose]
        }
    }

    pub(super) fn microphone(&self) -> (&'static str, &'static str, Buttons) {
        if self.failed {
            return (
                "Unavailable",
                "Restart once the startup issue is fixed.",
                Vec::new(),
            );
        }
        let Some(status) = self.status.as_ref() else {
            return (
                "Checking your microphone...",
                "This may take a moment.",
                Vec::new(),
            );
        };
        let retry = ("Retry", Action::RetryAudio);
        #[cfg(any(windows, target_os = "macos"))]
        let recovery = vec![retry, ("Sound settings", Action::SoundSettings)];
        #[cfg(target_os = "linux")]
        let recovery = vec![retry];
        match status.mic {
            MicState::Unknown => ("No microphone detected", "Connect a microphone.", recovery),
            MicState::Error => (
                "Can't read microphone status",
                "Check your audio input.",
                recovery,
            ),
            mic => {
                let state = match mic {
                    MicState::Muted => "Muted",
                    MicState::Mixed => "Some inputs are muted",
                    _ if status.capture_active => "In use",
                    _ if status.capture.complete => "Idle",
                    _ => "Usage unknown",
                };
                let detail = if status.locked {
                    if status.fresh {
                        "Door privacy is active."
                    } else {
                        "Mic locked. Check the Home Assistant door sensor."
                    }
                } else {
                    ""
                };
                let control = if status.can_unmute() && status.locked {
                    Some(("Unmute temporarily", Action::SetMicrophone(true)))
                } else if status.locked {
                    None
                } else if mic == MicState::Muted {
                    status
                        .can_unmute()
                        .then_some(("Unmute", Action::SetMicrophone(true)))
                } else {
                    Some(("Mute", Action::SetMicrophone(false)))
                };
                (state, detail, control.into_iter().collect())
            }
        }
    }

    pub fn set_notification_prefs(&mut self, prefs: NotificationPreferences) {
        self.notification_prefs = prefs;
        self.notification_summary = notification_summary(prefs);
    }

    fn notifications(&self, page: Page) -> (&str, Buttons) {
        use NotificationState::*;
        let configure = (page == Page::Permissions)
            .then_some(("Configure", Action::Navigate(Page::Notifications)));
        if !self.notification_prefs.enabled && self.notification != Unavailable {
            return (
                "Off in the app",
                btns([configure, Some(("Enable", Action::SetNotifications(true)))]),
            );
        }
        let primary = configure.or(Some(("Send test", Action::TestNotification)));
        match self.notification {
            Available => (
                &self.notification_summary,
                btns([primary, Some(("Turn off", Action::SetNotifications(false)))]),
            ),
            Unavailable => ("Notification service unavailable", Vec::new()),
            #[cfg(target_os = "macos")]
            Checking => ("Checking notification settings...", Vec::new()),
            #[cfg(target_os = "macos")]
            Ask => (
                "Enable to receive desktop alerts",
                btns([configure, Some(("Enable", Action::SetNotifications(true)))]),
            ),
            #[cfg(any(windows, target_os = "macos"))]
            SystemOff => (
                "Allow desktop notifications in your system settings.",
                btns([configure]),
            ),
            #[cfg(target_os = "macos")]
            SystemUnknown => ("Check system notification settings.", btns([configure])),
            #[cfg(target_os = "macos")]
            BannersOff => (
                "Enabled. Desktop banners are off.",
                btns([primary, Some(("Turn off", Action::SetNotifications(false)))]),
            ),
        }
    }

    #[cfg(any(windows, target_os = "macos"))]
    fn notification_access(&self) -> Option<bool> {
        match self.notification {
            NotificationState::Available => Some(true),
            NotificationState::SystemOff => Some(false),
            #[cfg(target_os = "macos")]
            NotificationState::Ask => Some(false),
            #[cfg(target_os = "macos")]
            NotificationState::BannersOff => Some(true),
            _ => None,
        }
    }

    pub(super) fn mqtt(&self) -> (&'static str, Buttons, MessageTone) {
        use MqttStatus::*;
        if self.failed {
            return (
                "Unavailable until HexaAgent restarts",
                Vec::new(),
                MessageTone::Error,
            );
        }
        let setup_btn = ("Connect", Action::EditMqtt);
        let manage_btn = ("Manage", Action::EditMqtt);
        let retry = ("Retry", Action::RetryMqtt);
        match self.status.as_ref().map(|s| s.mqtt) {
            None => (
                "Checking connection...",
                vec![manage_btn],
                MessageTone::Muted,
            ),
            Some(NotConfigured) => (
                "MQTT broker not configured",
                vec![setup_btn],
                MessageTone::Muted,
            ),
            Some(Connecting) => (
                "Connecting to the MQTT broker...",
                vec![manage_btn],
                MessageTone::Success,
            ),
            Some(Unreachable) => (
                "Can't reach the MQTT broker",
                vec![retry, manage_btn],
                MessageTone::Error,
            ),
            Some(ConnectionFailed) => (
                "Connection failed",
                vec![retry, manage_btn],
                MessageTone::Error,
            ),
            Some(SubscriptionFailed) => (
                "Broker topic access failed",
                vec![retry, manage_btn],
                MessageTone::Error,
            ),
            Some(Connected) => ("MQTT connected", vec![manage_btn], MessageTone::Success),
        }
    }

    fn ha_network(&self) -> (&'static str, MessageTone) {
        if !self.ha_configured {
            return ("Server connection not set up", MessageTone::Muted);
        }
        if let Some(status) = &self.status {
            if status.ha_offline {
                return ("Home Assistant is offline", MessageTone::Error);
            }
            if status.door_protection && status.fresh {
                return ("Home Assistant connected", MessageTone::Success);
            }
        }
        if let Some(status) = self.status.as_ref().map(|s| s.ha) {
            use crate::home_assistant::HaStatus;
            match status {
                HaStatus::Connected => return ("Home Assistant connected", MessageTone::Success),
                HaStatus::Offline | HaStatus::AuthenticationFailed => {
                    return (ha_label(status), MessageTone::Error);
                }
                _ => {}
            }
        }
        match self.ha_check {
            Some(true) => ("Connected on last connection test", MessageTone::Success),
            Some(false) => ("Home Assistant connection failed", MessageTone::Error),
            None => ("Server details saved", MessageTone::Muted),
        }
    }

    pub(super) fn rows(&self, page: Page) -> Vec<Row<'_>> {
        match page {
            Page::Network | Page::Welcome => self.rows_network(),
            Page::Exposure { presets: true } | Page::SetupExposure { custom: false } => {
                self.rows_exposure_presets(page)
            }
            Page::Exposure { presets: false } | Page::SetupExposure { custom: true } => {
                self.rows_exposure_groups()
            }
            Page::Commands => self.rows_commands(),
            Page::Shortcuts => self.rows_shortcuts(),
            Page::Microphone | Page::SetupPrivacy => self.rows_microphone(page),
            Page::FocusTargets { kind, offset, .. } => self.rows_focus_targets(kind, offset),
            Page::Tray => self.rows_tray(),
            Page::Notifications => self.rows_notifications(),
            Page::Plugins => self.rows_plugins(),
            Page::Plugin(_) => Vec::new(),
            Page::Permissions | Page::Finish => self.rows_permissions(page),
        }
    }

    fn rows_network(&self) -> Vec<Row<'_>> {
        let (mqtt, mqtt_buttons, mqtt_tone) = self.mqtt();
        let (ha, ha_tone) = self.ha_network();
        let ha_button = if self.ha_configured {
            "Manage"
        } else {
            "Connect"
        };
        vec![
            Row::simple(
                "Home Assistant server",
                [
                    ha,
                    "Connect for entity shortcuts, door privacy and Wake on LAN.",
                ],
                ha_tone,
                None,
                vec![(ha_button, Action::EditHa)],
            ),
            Row::simple(
                "MQTT broker",
                [mqtt, "Connect for desktop controls in Home Assistant."],
                mqtt_tone,
                None,
                mqtt_buttons,
            ),
        ]
    }

    fn rows_exposure_presets(&self, page: Page) -> Vec<Row<'_>> {
        let mut rows: Vec<_> = ExposurePreset::ALL
            .into_iter()
            .map(|preset| {
                let active = self.preset == Some(preset);
                Row::simple(
                    preset.title(),
                    [preset.description(), ""],
                    if active {
                        MessageTone::Success
                    } else {
                        MessageTone::Muted
                    },
                    active.then_some(("Active", BadgeTone::Success)),
                    btns([
                        (!self.failed && !active).then_some(("Apply", Action::ApplyPreset(preset)))
                    ]),
                )
            })
            .collect();
        if matches!(page, Page::SetupExposure { custom: false }) {
            rows.push(Row::simple(
                "Customize individual entities",
                [self.exposure_summary.as_str(), ""],
                MessageTone::Muted,
                None,
                btns([(!self.failed).then_some((
                    "Customize",
                    Action::Navigate(Page::SetupExposure { custom: true }),
                ))]),
            ));
            rows.push(Row::simple(
                "Power controls",
                [
                    "Lock, sleep, display off, restart, shutdown and Wake on LAN.",
                    "",
                ],
                MessageTone::Muted,
                None,
                btns([(!self.failed).then_some(("Power settings", Action::EditPower))]),
            ));
        }
        rows
    }

    fn rows_exposure_groups(&self) -> Vec<Row<'_>> {
        let mut rows: Vec<_> = Group::ALL
            .into_iter()
            .zip(&self.exposure)
            .map(|(group, detail)| {
                Row::simple(
                    group.title(),
                    [detail.as_str(), ""],
                    MessageTone::Muted,
                    None,
                    btns([
                        (!self.failed).then_some(("Choose entities", Action::EditExposure(group)))
                    ]),
                )
            })
            .collect();
        rows.push(Row::simple(
            "Power controls",
            [
                "Lock, sleep, display off, restart/shutdown (HA Config), Power.",
                "Wake on LAN also works through Home Assistant alone.",
            ],
            MessageTone::Muted,
            None,
            btns([(!self.failed).then_some(("Power settings", Action::EditPower))]),
        ));
        rows
    }

    fn rows_commands(&self) -> Vec<Row<'_>> {
        if self.commands.is_empty() {
            return vec![Row::simple(
                "No custom commands yet",
                [
                    "Add a local program, URL, or key combo to run from Home Assistant.",
                    "",
                ],
                MessageTone::Muted,
                None,
                Vec::new(),
            )];
        }
        self.commands
            .iter()
            .enumerate()
            .skip(self.commands_offset)
            .take(COMMANDS_PER_PAGE)
            .map(|(index, cmd)| {
                let kind = command_kind_label(cmd);
                let summary = command_summary(cmd);
                let detail = format!("{kind}  ·  {summary}");
                let buttons = if self.failed {
                    Vec::new()
                } else {
                    let test_label = if self.testing_command == Some(index) {
                        "Testing..."
                    } else {
                        "Test"
                    };
                    let remove_label = if self.confirm_remove_command == Some(index) {
                        "Confirm remove"
                    } else {
                        "Remove"
                    };
                    vec![
                        ("Edit", Action::EditCommand(index)),
                        (test_label, Action::TestCommand(index)),
                        (remove_label, Action::RemoveCommand(index)),
                        ("Expose", Action::SetCommandExposed(index, !cmd.enabled)),
                    ]
                };
                Row {
                    title: Cow::Borrowed(cmd.name.trim()),
                    detail: [Cow::Owned(detail), Cow::Borrowed("")],
                    detail_tone: MessageTone::Muted,
                    status: None,
                    buttons,
                }
            })
            .collect()
    }

    fn rows_shortcuts(&self) -> Vec<Row<'_>> {
        let mut rows = vec![Row::simple(
            "Microphone shortcut",
            [
                self.shortcut.detail.as_str(),
                "Toggle microphone mute from the keyboard.",
            ],
            MessageTone::Muted,
            Some(("Pinned", BadgeTone::Accent)),
            btns([
                (!self.failed && self.shortcut.enabled)
                    .then_some(("Disable", Action::DisableShortcut)),
                (!self.failed && self.shortcut.editable)
                    .then_some(("Change shortcut", Action::ChangeShortcut)),
            ]),
        )];
        if !self.ha_configured {
            rows.push(Row::simple(
                "Home Assistant not connected",
                [
                    "Connect Home Assistant in Connections to add entity shortcuts.",
                    "",
                ],
                MessageTone::Muted,
                None,
                btns([(!self.failed).then_some(("Connect", Action::EditHa))]),
            ));
        } else if !self.ha_shortcuts_available {
            rows.push(Row::simple(
                "Global shortcuts unavailable",
                [
                    "Global shortcuts are unavailable in this desktop session.",
                    "",
                ],
                MessageTone::Muted,
                None,
                Vec::new(),
            ));
        } else if self.ha_bindings.is_empty() {
            rows.push(Row::simple(
                "No Home Assistant shortcuts yet",
                [
                    "Add a shortcut to control a Home Assistant entity from your keyboard.",
                    "",
                ],
                MessageTone::Muted,
                None,
                Vec::new(),
            ));
        } else {
            for (index, binding) in self
                .ha_bindings
                .iter()
                .enumerate()
                .skip(self.shortcuts_offset)
                .take(SHORTCUTS_PER_PAGE)
            {
                let detail = format!("{}  ·  {}", binding.action.label(), binding.entity_id);
                let buttons = if self.failed {
                    Vec::new()
                } else {
                    let remove_label = if self.confirm_remove_shortcut == Some(index) {
                        "Confirm remove"
                    } else {
                        "Remove"
                    };
                    vec![
                        ("Keys", Action::EditHaShortcutKeys(index)),
                        ("Action", Action::EditHaShortcutTarget(index)),
                        (remove_label, Action::RemoveHaShortcut(index)),
                        (
                            "Notify",
                            Action::SetHaShortcutNotify(index, !binding.notify),
                        ),
                    ]
                };
                rows.push(Row {
                    title: Cow::Borrowed(binding.chord.as_str()),
                    detail: [Cow::Owned(detail), Cow::Borrowed("")],
                    detail_tone: MessageTone::Muted,
                    status: None,
                    buttons,
                });
            }
        }
        rows
    }

    fn rows_microphone(&self, page: Page) -> Vec<Row<'_>> {
        let (microphone, detail, buttons) = self.microphone();
        let released = self
            .status
            .as_ref()
            .is_some_and(|status| status.mic_released);
        // In Settings, the header status bar already displays live mic state & Mute/Unmute.
        // Only show the dedicated Microphone row during onboarding or when recovery/override applies.
        let show_mic_row = page == Page::SetupPrivacy
            || self.failed
            || self
                .status
                .as_ref()
                .is_none_or(|s| s.locked || matches!(s.mic, MicState::Error | MicState::Unknown));
        let mut rows = Vec::with_capacity(5);
        if show_mic_row {
            rows.push(Row::simple(
                "Microphone",
                [microphone, detail],
                MessageTone::Muted,
                None,
                buttons,
            ));
        }
        rows.extend([
            Row::simple(
                "Mute when a door opens",
                [
                    if self.door_enabled
                        && self.status.as_ref().is_some_and(|status| status.ha_offline)
                    {
                        "Paused while Home Assistant is offline."
                    } else if self.door_enabled {
                        "On. The mic restores after the door closes."
                    } else {
                        "Off. Choose a door sensor to enable door privacy."
                    },
                    self.door_sensor.as_deref().unwrap_or(""),
                ],
                MessageTone::Muted,
                None,
                self.door_buttons(),
            ),
            Row::simple(
                "Allow unmute while the door is open",
                [
                    if released {
                        "Unmuted for this door opening."
                    } else if self.allow_mic_override {
                        "On. You can unmute for the current opening."
                    } else {
                        "Off. The mic stays muted while the door is open."
                    },
                    "The next door opening mutes the mic again.",
                ],
                MessageTone::Muted,
                None,
                btns([(!self.failed).then_some((
                    toggle_label(self.allow_mic_override),
                    Action::SetMicOverride(!self.allow_mic_override),
                ))]),
            ),
            Row::simple(
                "Switch desktop focus when a door opens",
                [
                    self.focus_target.as_ref().map_or("Off", Target::label),
                    if self.focus_target.is_some() && !self.door_enabled {
                        "Turn on door privacy to use this target."
                    } else {
                        "Choose a running app, window, or connected display."
                    },
                ],
                MessageTone::Muted,
                None,
                if self.failed {
                    Vec::new()
                } else {
                    btns([
                        self.focus_target
                            .as_ref()
                            .map(|_| ("Turn off", Action::SetFocusTarget(None))),
                        Some(("Choose target", Action::ChooseFocusTarget)),
                    ])
                },
            ),
        ]);
        if self.focus_target.is_some() {
            rows.push(Row::simple(
                "Return to previous app when the door closes",
                [if self.restore_focus { "On" } else { "Off" }, ""],
                MessageTone::Muted,
                None,
                btns([(!self.failed).then_some((
                    toggle_label(self.restore_focus),
                    Action::SetRestoreFocus(!self.restore_focus),
                ))]),
            ));
        }
        rows
    }

    fn rows_focus_targets(
        &self,
        kind: super::super::focus_target::Kind,
        offset: usize,
    ) -> Vec<Row<'_>> {
        let rows: Vec<_> = self
            .targets(kind)
            .skip(offset)
            .take(TARGETS_PER_PAGE)
            .map(|(index, target)| {
                Row::simple(
                    target.label(),
                    [target.detail(), ""],
                    MessageTone::Muted,
                    None,
                    vec![("Use", Action::SetFocusTarget(Some(index)))],
                )
            })
            .collect();
        if !rows.is_empty() {
            return rows;
        }
        let (title, detail) = match &self.focus_targets {
            None => ("Looking for desktop targets...", ""),
            Some(Err(error)) => ("Desktop targets unavailable", error.as_str()),
            Some(Ok(_)) => (
                "No targets in this list",
                "Open a window or connect a display, then refresh.",
            ),
        };
        vec![Row::simple(
            title,
            [detail, ""],
            MessageTone::Muted,
            None,
            Vec::new(),
        )]
    }

    fn rows_tray(&self) -> Vec<Row<'_>> {
        let mut rows: Vec<Row<'_>> = TrayItem::ALL
            .into_iter()
            .map(|item| {
                let shown = self.tray.get(item);
                let (detail, button) = if item.shows_on_error() {
                    if shown {
                        ("Always shown", "Only on error")
                    } else {
                        ("Only shown when there is an error", "Always show")
                    }
                } else if shown {
                    ("Shown in menu", "Hide")
                } else {
                    ("Hidden from menu", "Show")
                };
                Row::simple(
                    item.label(),
                    [detail, ""],
                    MessageTone::Muted,
                    None,
                    vec![(button, Action::ShowTrayItem(item, !shown))],
                )
            })
            .collect();

        for (index, plugin) in self.plugins.iter().enumerate() {
            if !plugin.has_capability("tray") {
                continue;
            }
            let shown = self.tray.plugin_shown(&plugin.id);
            let (detail, button) = if shown {
                ("Plugin status & toggle in menu", "Hide")
            } else {
                ("Hidden from menu", "Show")
            };
            rows.push(Row {
                title: Cow::Borrowed(plugin.name.as_str()),
                detail: [Cow::Borrowed(detail), Cow::Borrowed("")],
                detail_tone: MessageTone::Muted,
                status: None,
                buttons: vec![(button, Action::ShowPluginTray(index, !shown))],
            });
        }
        rows
    }

    fn rows_notifications(&self) -> Vec<Row<'_>> {
        let mut rows: Vec<_> = NotificationCategory::ALL
            .into_iter()
            .map(|category| {
                let on = self.notification_prefs.get(category);
                let detail = if !self.notification_prefs.enabled {
                    "Paused while desktop notifications are off."
                } else if on {
                    category.description()
                } else {
                    "Off"
                };
                Row::simple(
                    category.label(),
                    [detail, ""],
                    MessageTone::Muted,
                    None,
                    vec![(
                        toggle_label(on),
                        Action::SetNotificationCategory(category, !on),
                    )],
                )
            })
            .collect();
        let sound = self.notification_prefs.alert_sound;
        rows.push(Row::simple(
            "Alert sound",
            [
                if sound {
                    "Play sound for privacy, muted-mic, and connection warnings."
                } else {
                    "Off — routine and privacy alerts stay silent."
                },
                "",
            ],
            MessageTone::Muted,
            None,
            vec![(toggle_label(sound), Action::SetNotificationSound(!sound))],
        ));
        rows
    }

    fn rows_permissions(&self, page: Page) -> Vec<Row<'_>> {
        let (notifications, notification_buttons) = self.notifications(page);
        let mut rows = vec![
            Row::simple(
                "Start at login",
                [self.login.0, ""],
                MessageTone::Muted,
                None,
                btns([self.login.1]),
            ),
            Row::simple(
                "Desktop notifications",
                [notifications, ""],
                MessageTone::Muted,
                None,
                notification_buttons,
            ),
        ];
        #[cfg(any(windows, target_os = "macos"))]
        {
            let (status, btn_label) = permission_parts(self.notification_access());
            rows.push(Row::simple(
                "Notification permission",
                ["Allow HexaAgent to show desktop alerts.", ""],
                MessageTone::Muted,
                status,
                vec![(btn_label, Action::NotificationSettings)],
            ));
        }
        #[cfg(target_os = "macos")]
        {
            if super::super::macos_setup::has_local_network_settings() {
                rows.push(Row::simple(
                    "Local network",
                    ["Choose Local Network in Privacy & Security.", ""],
                    MessageTone::Muted,
                    None,
                    vec![("Open settings", Action::LocalNetworkSettings)],
                ));
            }
            let (media_status, media_btn) = permission_parts(self.media_permission);
            rows.push(Row::simple(
                "Media keys and Lock",
                [
                    crate::macos_key_access::settings_name(),
                    "Allow HexaAgent to send system keys.",
                ],
                MessageTone::Muted,
                media_status,
                vec![(media_btn, Action::MediaPermissionSettings)],
            ));
            let (auto_status, auto_btn) = permission_parts(self.automation_permission);
            rows.push(Row::simple(
                "Shutdown",
                [
                    "Allow HexaAgent to control System Events in Automation.",
                    "",
                ],
                MessageTone::Muted,
                auto_status,
                vec![(auto_btn, Action::AutomationSettings)],
            ));
        }
        #[cfg(not(target_os = "macos"))]
        rows.push(Row::simple(
            "Find HexaAgent",
            tray_location(),
            MessageTone::Muted,
            None,
            #[cfg(windows)]
            vec![("Taskbar settings", Action::TaskbarSettings)],
            #[cfg(not(windows))]
            Vec::new(),
        ));
        rows
    }

    fn rows_plugins(&self) -> Vec<Row<'_>> {
        let mut rows: Vec<Row<'_>> = Vec::new();
        let catalog_entries: &[crate::plugins::catalog::CatalogPlugin] = match &self.plugin_catalog
        {
            Some(Ok(entries)) => entries.as_slice(),
            _ => &[],
        };

        for (index, plugin) in self.plugins.iter().enumerate() {
            let title = if plugin.version.is_empty() {
                Cow::Borrowed(plugin.name.as_str())
            } else {
                Cow::Owned(format!("{}  v{}", plugin.name, plugin.version))
            };
            let detail = if !plugin.detail.is_empty() {
                Cow::Borrowed(plugin.detail.as_str())
            } else if !plugin.description.is_empty() {
                Cow::Borrowed(plugin.description.as_str())
            } else {
                Cow::Borrowed("")
            };
            let detail_tone = match plugin.state {
                PluginState::Crashed { .. } => MessageTone::Error,
                _ => MessageTone::Muted,
            };
            let mut buttons = Vec::new();
            if plugin.has_capability("ui") || plugin.ui.is_some() {
                buttons.push(("Open", Action::Navigate(Page::Plugin(index))));
            }
            if let Some((cat_idx, _)) = catalog_entries.iter().enumerate().find(|(_, c)| {
                c.id == plugin.id && !c.version.is_empty() && c.version != plugin.version
            }) {
                let label = if self.installing_plugin.as_ref() == Some(&plugin.id) {
                    "Updating..."
                } else {
                    "Update"
                };
                buttons.push((label, Action::InstallCatalogPlugin(cat_idx)));
            }
            if plugin.enabled
                && matches!(
                    plugin.state,
                    PluginState::Running | PluginState::Crashed { .. }
                )
            {
                buttons.push(("Restart", Action::RestartPlugin(index)));
            }
            let uninstall_label = if self.confirm_uninstall_plugin == Some(index) {
                "Confirm uninstall"
            } else {
                "Uninstall"
            };
            buttons.push((uninstall_label, Action::UninstallPlugin(index)));
            buttons.push((
                toggle_label(plugin.enabled),
                Action::SetPluginEnabled(index, !plugin.enabled),
            ));
            rows.push(Row {
                title,
                detail: [detail, Cow::Borrowed("")],
                detail_tone,
                status: Some((
                    Cow::Borrowed(plugin.badge.as_str()),
                    tone_to_badge(plugin.tone),
                )),
                buttons,
            });
        }

        // Available catalog plugins not yet installed.
        for (cat_idx, entry) in catalog_entries.iter().enumerate() {
            if self.plugins.iter().any(|p| p.id == entry.id) {
                continue;
            }
            let title = if entry.version.is_empty() {
                Cow::Borrowed(entry.name.as_str())
            } else {
                Cow::Owned(format!("{}  v{}", entry.name, entry.version))
            };
            let label = if self.installing_plugin.as_ref() == Some(&entry.id) {
                "Installing..."
            } else {
                "Install"
            };
            rows.push(Row {
                title,
                detail: [Cow::Borrowed(entry.description.as_str()), Cow::Borrowed("")],
                detail_tone: MessageTone::Muted,
                status: Some((Cow::Borrowed("Available"), BadgeTone::Muted)),
                buttons: vec![(label, Action::InstallCatalogPlugin(cat_idx))],
            });
        }

        if rows.is_empty() {
            let detail = match &self.plugin_catalog {
                None => "Checking available plugins...",
                Some(Ok(_)) => {
                    "No plugins installed. Drop a plugin folder into the plugins folder and click Rescan."
                }
                Some(Err(err)) => err.as_str(),
            };
            rows.push(Row::simple(
                "No plugins installed",
                [detail, ""],
                MessageTone::Muted,
                None,
                Vec::new(),
            ));
        }
        rows
    }
}

pub fn notification_summary(prefs: NotificationPreferences) -> String {
    let enabled = prefs.enabled_count();
    let total = NotificationCategory::ALL.len();
    format!("{enabled} of {total} alert types enabled")
}

pub(super) fn toggle_label(enabled: bool) -> &'static str {
    if enabled { "Turn off" } else { "Turn on" }
}

#[cfg(any(windows, target_os = "macos"))]
fn permission_parts(granted: Option<bool>) -> (Option<(&'static str, BadgeTone)>, &'static str) {
    match granted {
        Some(true) => (Some(("Granted", BadgeTone::Success)), "Open settings"),
        Some(false) => (Some(("Not granted", BadgeTone::Warning)), "Open settings"),
        None => (None, "Check settings"),
    }
}

pub(super) fn tray_location() -> [&'static str; 2] {
    if cfg!(target_os = "macos") {
        [
            "Look for the microphone icon in the menu bar.",
            "Open its menu to return to Settings.",
        ]
    } else if cfg!(windows) {
        [
            "Look for the microphone icon near the clock.",
            "Open its menu for Settings. Check hidden icons if needed.",
        ]
    } else {
        [
            "Look for the microphone icon in the system tray.",
            "Open its menu to return to Settings.",
        ]
    }
}

fn btns<const N: usize>(items: [Option<OptionButton>; N]) -> Buttons {
    items.into_iter().flatten().collect()
}
