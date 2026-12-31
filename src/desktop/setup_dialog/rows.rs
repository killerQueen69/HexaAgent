//! Page row builders and status summaries for the setup/settings dialog.
use super::super::commands_dialog::{command_kind_label, command_summary};
use super::super::dialog_canvas::{BadgeTone, MessageTone};
use super::super::indicator::{TrayItem, ha_label};
use super::super::mqtt_dialog::Group;
use super::super::notifications::{NotificationCategory, NotificationPreferences};
use super::plugin_page::tone_to_badge;
use super::{
    Action, Buttons, COMMANDS_PER_PAGE, NotificationState, OptionButton, Page, Row,
    SHORTCUTS_PER_PAGE, TRAY_TAB_LABEL, View,
};
use crate::{agent::MqttStatus, mqtt_config::ExposurePreset, plugins::PluginState};
use std::borrow::Cow;

impl View {
    pub(super) fn status_badges(&self) -> Vec<(&'static str, Cow<'static, str>, BadgeTone)> {
        let ha_badge = || {
            if !self.ha_configured {
                ("HA", Cow::Borrowed("Off"), BadgeTone::Muted)
            } else {
                use crate::home_assistant::HaStatus;
                let (val, tone) = match self.status.as_ref().map(|s| s.ha) {
                    Some(HaStatus::Connected) => ("Connected", BadgeTone::Success),
                    Some(HaStatus::Offline) => ("Offline", BadgeTone::Error),
                    Some(HaStatus::AuthenticationFailed) => ("Auth error", BadgeTone::Error),
                    Some(HaStatus::Connecting) => ("Connecting", BadgeTone::Accent),
                    _ if self.ha_check == Some(true) => ("Ready", BadgeTone::Success),
                    _ if self.ha_check == Some(false) => ("Failed", BadgeTone::Error),
                    _ => ("Saved", BadgeTone::Muted),
                };
                ("HA", Cow::Borrowed(val), tone)
            }
        };
        if !self.host_features {
            let running = self
                .plugins
                .iter()
                .filter(|p| matches!(p.state, PluginState::Running))
                .count();
            let plugins_badge = if running > 0 {
                (
                    "Plugins",
                    Cow::Owned(format!("{running} active")),
                    BadgeTone::Success,
                )
            } else if !self.plugins.is_empty() {
                (
                    "Plugins",
                    Cow::Owned(format!("{} installed", self.plugins.len())),
                    BadgeTone::Muted,
                )
            } else {
                ("Plugins", Cow::Borrowed("None installed"), BadgeTone::Muted)
            };
            return vec![plugins_badge];
        }
        let mic = if self.failed {
            ("Mic", Cow::Borrowed("Stopped"), BadgeTone::Error)
        } else {
            match self.status.as_ref().and_then(|s| s.capture.in_use()) {
                Some(true) => ("Mic", Cow::Borrowed("In use"), BadgeTone::Accent),
                Some(false) => ("Mic", Cow::Borrowed("Idle"), BadgeTone::Success),
                None => ("Mic", Cow::Borrowed("Checking"), BadgeTone::Muted),
            }
        };
        let mqtt = if self.failed {
            ("MQTT", Cow::Borrowed("Stopped"), BadgeTone::Error)
        } else {
            match self.status.as_ref().map(|s| s.mqtt) {
                None | Some(MqttStatus::NotConfigured) => {
                    ("MQTT", Cow::Borrowed("Off"), BadgeTone::Muted)
                }
                Some(MqttStatus::Connecting) => {
                    ("MQTT", Cow::Borrowed("Connecting"), BadgeTone::Accent)
                }
                Some(MqttStatus::Connected) => {
                    ("MQTT", Cow::Borrowed("Connected"), BadgeTone::Success)
                }
                Some(
                    MqttStatus::Unreachable
                    | MqttStatus::ConnectionFailed
                    | MqttStatus::SubscriptionFailed,
                ) => ("MQTT", Cow::Borrowed("Error"), BadgeTone::Error),
            }
        };
        vec![mic, ha_badge(), mqtt]
    }

    pub(super) fn header_action(&self) -> Option<OptionButton> {
        if self.failed {
            return Some(("Open log", Action::OpenLog));
        }
        None
    }

    pub fn set_notification_prefs(&mut self, prefs: NotificationPreferences) {
        self.notification_prefs = prefs;
        self.notification_summary = notification_summary(prefs);
    }

    fn notifications(&self, page: Page) -> (&str, Buttons) {
        use NotificationState::*;
        let configure = (page == Page::Settings)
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
            Page::Welcome => self.rows_welcome(),
            Page::Network | Page::SetupConnections => self.rows_network(page),
            Page::Exposure { presets: true } | Page::SetupExposure { custom: false } => {
                self.rows_exposure_presets(page)
            }
            Page::Exposure { presets: false } | Page::SetupExposure { custom: true } => {
                self.rows_exposure_groups()
            }
            Page::Commands => self.rows_commands(),
            Page::Shortcuts => self.rows_shortcuts(),
            Page::Tray => self.rows_tray(),
            Page::Notifications => self.rows_notifications(),
            Page::Plugins | Page::SetupPlugins => self.rows_plugins(),
            Page::Plugin(_) => Vec::new(),
            Page::Settings => self.rows_settings(),
            Page::Permissions => self.rows_permissions_page(),
            Page::Finish => self.rows_finish(),
        }
    }

    fn rows_welcome(&self) -> Vec<Row<'_>> {
        vec![
            Row::simple(
                "Home Assistant & Desktop",
                [
                    "Expose mic, camera, media, power, and commands to Home Assistant.",
                    "Includes full plugin support.",
                ],
                MessageTone::Muted,
                self.host_features
                    .then_some(("Selected", BadgeTone::Success)),
                vec![("Full setup", Action::ChooseSetupMode(true))],
            ),
            Row::simple(
                "Plugins only",
                [
                    "Run plugins without Home Assistant, MQTT, or desktop monitoring.",
                    "HA features stay paused and can be enabled anytime in Settings.",
                ],
                MessageTone::Muted,
                (!self.host_features).then_some(("Selected", BadgeTone::Success)),
                vec![("Use plugins only", Action::ChooseSetupMode(false))],
            ),
        ]
    }

    fn rows_network(&self, page: Page) -> Vec<Row<'_>> {
        if !self.host_features && page != Page::SetupConnections {
            return vec![
                Row::simple(
                    "Home Assistant server",
                    [
                        "Paused while HA features are off.",
                        "Enable HA features to connect Home Assistant and HA plugins.",
                    ],
                    MessageTone::Muted,
                    None,
                    vec![("Enable HA features", Action::SetHostFeatures(true))],
                ),
                Row::simple(
                    "MQTT broker",
                    [
                        "Paused while HA features are off.",
                        "Enable HA features to expose desktop controls over MQTT.",
                    ],
                    MessageTone::Muted,
                    None,
                    vec![("Enable HA features", Action::SetHostFeatures(true))],
                ),
            ];
        }
        let (ha, ha_tone) = self.ha_network();
        let ha_button = if self.ha_configured {
            "Manage"
        } else {
            "Connect"
        };
        let (mqtt, mqtt_buttons, mqtt_tone) = self.mqtt();
        vec![
            Row::simple(
                "Home Assistant server",
                [
                    ha,
                    "Connect for entity shortcuts, Wake on LAN, and plugins.",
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
        let mut rows = Vec::new();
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

    fn rows_tray(&self) -> Vec<Row<'_>> {
        if !self.host_features {
            return vec![Row::simple(
                "HA status indicators",
                [
                    "Mic, camera, Home Assistant, and MQTT tray rows are paused while HA features are off.",
                    "",
                ],
                MessageTone::Muted,
                None,
                vec![("Enable HA features", Action::SetHostFeatures(true))],
            )];
        }
        TrayItem::ALL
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
            .collect()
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

    fn rows_settings(&self) -> Vec<Row<'_>> {
        let (notifications, notification_buttons) = self.notifications(Page::Settings);
        let host_detail = if self.host_features {
            "Connect Home Assistant and MQTT, monitor mic/camera, and run HA plugins."
        } else {
            "Off — Home Assistant, MQTT, host monitoring, and HA plugins are disabled."
        };
        let tray_detail = if !self.host_features {
            "HA status items paused while HA features are off."
        } else if cfg!(target_os = "macos") {
            "Choose which status items appear in the menu bar."
        } else {
            "Choose which status items appear in the system tray."
        };
        let permissions_detail = if self.host_features {
            "System access for notifications, local network, media keys, and shutdown."
        } else {
            "System access for desktop notifications."
        };
        let mut rows = vec![Row::simple(
            "HA features",
            [host_detail, ""],
            MessageTone::Muted,
            None,
            vec![(
                toggle_label(self.host_features),
                Action::SetHostFeatures(!self.host_features),
            )],
        )];
        if self.host_features {
            let widgets_detail = if self.widgets_enabled {
                #[cfg(target_os = "macos")]
                {
                    "On — add and configure controls in macOS Control Center or Desktop Widgets."
                }
                #[cfg(windows)]
                {
                    "On — live Home Assistant widget bridge and Windows Widgets provider running."
                }
                #[cfg(target_os = "linux")]
                {
                    "On — live Home Assistant widget bridge running for Plasma, GNOME, and CLI."
                }
            } else {
                "Off — widget bridge, extension, and live entity sync are stopped."
            };
            #[cfg_attr(target_os = "macos", allow(unused_mut))]
            let mut widget_buttons = vec![(
                toggle_label(self.widgets_enabled),
                Action::SetWidgetsEnabled(!self.widgets_enabled),
            )];
            #[cfg(windows)]
            if self.widgets_enabled && !self.failed {
                let platform_btn = if crate::widgets::windows::is_sparse_package_registered() {
                    ("Unregister", Action::RemovePlatformWidget)
                } else {
                    ("Register", Action::InstallPlatformWidget)
                };
                widget_buttons.insert(0, platform_btn);
            }
            #[cfg(target_os = "linux")]
            if self.widgets_enabled && !self.failed {
                widget_buttons.insert(0, ("Install", Action::InstallPlatformWidget));
            }
            rows.push(Row::simple(
                "Native widgets",
                [widgets_detail, ""],
                MessageTone::Muted,
                None,
                widget_buttons,
            ));
        }
        rows.extend([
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
            Row::simple(
                TRAY_TAB_LABEL,
                [tray_detail, ""],
                MessageTone::Muted,
                None,
                vec![("Configure", Action::Navigate(Page::Tray))],
            ),
            Row::simple(
                "Permissions",
                [permissions_detail, ""],
                MessageTone::Muted,
                None,
                vec![("Manage", Action::Navigate(Page::Permissions))],
            ),
        ]);
        rows
    }

    #[cfg_attr(target_os = "linux", allow(clippy::vec_init_then_push))]
    fn rows_permissions_page(&self) -> Vec<Row<'_>> {
        let mut rows = Vec::new();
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
        if self.host_features {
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

    fn rows_finish(&self) -> Vec<Row<'_>> {
        let (notifications, notification_buttons) = self.notifications(Page::Finish);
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
        rows.extend(self.rows_permissions_page());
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
            let detail_tone =
                if plugin.ha_blocked || matches!(plugin.state, PluginState::Crashed { .. }) {
                    MessageTone::Error
                } else {
                    MessageTone::Muted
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
            if !plugin.ha_blocked
                && plugin.enabled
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
            if plugin.ha_blocked {
                buttons.push(("Enable HA features", Action::SetHostFeatures(true)));
            } else {
                buttons.push((
                    toggle_label(plugin.enabled),
                    Action::SetPluginEnabled(index, !plugin.enabled),
                ));
            }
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
