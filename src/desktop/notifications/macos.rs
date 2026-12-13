use super::{
    super::mic_icon, LocalAction, LocalIcon, LocalNotification, MAX_STACKED_NOTIFICATIONS,
    NotificationStack,
};
use crate::{
    agent::{InboundNotification, NotificationActionEvent},
    logging::log,
};
use anyhow::{Result, anyhow, ensure};
use block2::{DynBlock, RcBlock};
use objc2::{AnyThread, define_class, rc::Retained, runtime::ProtocolObject};
use objc2_core_foundation::CFURL;
use objc2_foundation::{
    NSArray, NSBundle, NSError, NSObject, NSObjectProtocol, NSSet, NSString, NSURL,
};
use objc2_user_notifications::{
    UNAlertStyle, UNAuthorizationOptions, UNAuthorizationStatus, UNErrorCode,
    UNMutableNotificationContent, UNNotification, UNNotificationAction,
    UNNotificationActionOptionNone, UNNotificationAttachment, UNNotificationCategory,
    UNNotificationCategoryOptions, UNNotificationDefaultActionIdentifier,
    UNNotificationDismissActionIdentifier, UNNotificationPresentationOptions,
    UNNotificationRequest, UNNotificationResponse, UNNotificationSetting, UNNotificationSettings,
    UNNotificationSound, UNTextInputNotificationAction, UNTextInputNotificationResponse,
    UNUserNotificationCenter, UNUserNotificationCenterDelegate,
};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    path::{Path, PathBuf},
    ptr::NonNull,
    sync::{Arc, Mutex},
};

type ActionCallback = Arc<dyn Fn(NotificationActionEvent) + Send + Sync>;
type LocalActionCallback = Arc<dyn Fn(LocalAction) + Send + Sync>;

static ACTION_HANDLER: Mutex<Option<ActionCallback>> = Mutex::new(None);
static LOCAL_ACTION_HANDLER: Mutex<Option<LocalActionCallback>> = Mutex::new(None);
const INBOUND_PREFIX: &str = "ha:";
const LOCAL_PREFIX: &str = "local:";
const MAX_CATEGORIES: usize = MAX_STACKED_NOTIFICATIONS;

#[link(name = "CoreServices", kind = "framework")]
unsafe extern "C" {
    fn LSRegisterURL(url: *const CFURL, update: u8) -> i32;
}

fn register_app_bundle(bundle: &NSBundle) -> Result<()> {
    let url = bundle.bundleURL();
    // SAFETY: The file URL belongs to our main bundle and is retained for the call.
    let status = unsafe { LSRegisterURL(url.as_ref(), 1) };
    ensure!(
        status == 0,
        "Launch Services registration failed ({status})"
    );
    Ok(())
}

fn notification_attachment(
    icon: LocalIcon,
) -> Result<(Retained<UNNotificationAttachment>, tempfile::TempPath)> {
    let mut image = tempfile::Builder::new().suffix(".png").tempfile()?;
    mic_icon::write_notification_thumbnail(image.as_file_mut(), icon)?;
    let image = image.into_temp_path();
    let filename = image
        .to_str()
        .ok_or_else(|| anyhow!("Invalid notification image path"))?;
    let url = NSURL::fileURLWithPath_isDirectory(&NSString::from_str(filename), false);
    // SAFETY: The attachment uses a valid PNG file URL and default options.
    let attachment = unsafe {
        UNNotificationAttachment::attachmentWithIdentifier_URL_options_error(
            &NSString::from_str("local-icon"),
            &url,
            None,
        )
    }
    .map_err(|error| anyhow!("{error}"))?;
    Ok((attachment, image))
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "HexaAgentNotificationDelegate"]
    struct NotificationDelegate;

    unsafe impl NSObjectProtocol for NotificationDelegate {}

    unsafe impl UNUserNotificationCenterDelegate for NotificationDelegate {
        #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
        fn present(
            &self,
            _center: &UNUserNotificationCenter,
            _notification: &UNNotification,
            completion: &DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
        ) {
            completion.call((UNNotificationPresentationOptions::Banner
                | UNNotificationPresentationOptions::List
                | UNNotificationPresentationOptions::Sound,));
        }

        #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
        fn receive_response(
            &self,
            _center: &UNUserNotificationCenter,
            response: &UNNotificationResponse,
            completion: &DynBlock<dyn Fn()>,
        ) {
            let identifier = response.notification().request().identifier().to_string();
            if let Some(notification_id) = identifier.strip_prefix(INBOUND_PREFIX) {
                let raw_action = response.actionIdentifier();
                // SAFETY: Framework notification action identifier constants are immutable NSStrings.
                let (default_id, dismiss_id) = unsafe {
                    (
                        UNNotificationDefaultActionIdentifier,
                        UNNotificationDismissActionIdentifier,
                    )
                };
                let event = if &*raw_action == dismiss_id {
                    NotificationActionEvent {
                        event_type: "dismissed",
                        notification_id: notification_id.to_owned(),
                        action_id: None,
                        reply: None,
                    }
                } else if &*raw_action == default_id {
                    NotificationActionEvent {
                        event_type: "action",
                        notification_id: notification_id.to_owned(),
                        action_id: Some("default".into()),
                        reply: None,
                    }
                } else if let Some(text_response) =
                    response.downcast_ref::<UNTextInputNotificationResponse>()
                {
                    NotificationActionEvent {
                        event_type: "reply",
                        notification_id: notification_id.to_owned(),
                        action_id: Some(raw_action.to_string()),
                        reply: Some(text_response.userText().to_string()),
                    }
                } else {
                    NotificationActionEvent {
                        event_type: "action",
                        notification_id: notification_id.to_owned(),
                        action_id: Some(raw_action.to_string()),
                        reply: None,
                    }
                };
                let callback = ACTION_HANDLER.lock().ok().and_then(|guard| guard.clone());
                if let Some(callback) = callback {
                    callback(event);
                }
            } else if identifier.starts_with(LOCAL_PREFIX) {
                let raw_action = response.actionIdentifier().to_string();
                if let Some(action) = LocalAction::from_id(&raw_action) {
                    let callback = LOCAL_ACTION_HANDLER
                        .lock()
                        .ok()
                        .and_then(|guard| guard.clone());
                    if let Some(callback) = callback {
                        callback(action);
                    }
                }
            }
            completion.call(());
        }
    }
);

pub struct Notifications {
    center: Retained<UNUserNotificationCenter>,
    _delegate: Retained<NotificationDelegate>,
    categories: RefCell<VecDeque<Retained<UNNotificationCategory>>>,
    local_categories: RefCell<Vec<Retained<UNNotificationCategory>>>,
    stacked: RefCell<NotificationStack<String>>,
    next_stack_id: Cell<u64>,
    path: PathBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotificationSetup {
    Ask,
    Off,
    BannersOff,
    Ready,
    Unknown,
}

impl NotificationSetup {
    fn from_settings(
        authorization: UNAuthorizationStatus,
        alert_setting: UNNotificationSetting,
        style: UNAlertStyle,
    ) -> Self {
        match authorization {
            UNAuthorizationStatus::NotDetermined => Self::Ask,
            UNAuthorizationStatus::Denied => Self::Off,
            UNAuthorizationStatus::Authorized
                if alert_setting == UNNotificationSetting::Enabled
                    && style != UNAlertStyle::None =>
            {
                Self::Ready
            }
            UNAuthorizationStatus::Authorized | UNAuthorizationStatus::Provisional => {
                Self::BannersOff
            }
            _ => Self::Unknown,
        }
    }
}

impl Notifications {
    pub fn new(path: &Path) -> Result<Self> {
        let bundle = NSBundle::mainBundle();
        ensure!(
            bundle.bundleIdentifier().is_some(),
            "macOS notifications require running from the app bundle"
        );
        if let Err(error) = register_app_bundle(&bundle) {
            log(
                path,
                &format!("Could not refresh the macOS app registration: {error:#}"),
            );
        }
        // SAFETY: NSObject's init also initializes this subclass with no ivars.
        let delegate: Retained<NotificationDelegate> =
            unsafe { objc2::msg_send![NotificationDelegate::alloc(), init] };
        let center = UNUserNotificationCenter::currentNotificationCenter();
        center.removeAllPendingNotificationRequests();
        center.removeAllDeliveredNotifications();
        center.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        Ok(Self {
            center,
            _delegate: delegate,
            categories: RefCell::new(VecDeque::new()),
            local_categories: RefCell::new(Vec::new()),
            stacked: RefCell::new(NotificationStack::new(MAX_STACKED_NOTIFICATIONS)),
            next_stack_id: Cell::new(0),
            path: path.into(),
        })
    }

    pub fn set_action_handler(&self, handler: ActionCallback) {
        if let Ok(mut guard) = ACTION_HANDLER.lock() {
            *guard = Some(handler);
        }
    }

    pub fn set_local_action_handler(&self, handler: LocalActionCallback) {
        if let Ok(mut guard) = LOCAL_ACTION_HANDLER.lock() {
            *guard = Some(handler);
        }
    }

    fn sync_categories(&self) {
        let inbound = self.categories.borrow();
        let local = self.local_categories.borrow();
        let mut refs: Vec<&UNNotificationCategory> =
            Vec::with_capacity(inbound.len() + local.len());
        refs.extend(inbound.iter().map(|c| &**c));
        refs.extend(local.iter().map(|c| &**c));
        let set = NSSet::from_slice(&refs);
        self.center.setNotificationCategories(&set);
    }

    pub fn clear(&self) {
        self.stacked.borrow_mut().clear();
        self.center.removeAllPendingNotificationRequests();
        self.center.removeAllDeliveredNotifications();
    }

    fn track_stacked(&self, identifier: &str) {
        if let Some(evicted) = self.stacked.borrow_mut().push(identifier.to_owned()) {
            let evicted = NSString::from_str(&evicted);
            let ids = NSArray::from_slice(&[&*evicted]);
            self.center
                .removePendingNotificationRequestsWithIdentifiers(&ids);
            self.center
                .removeDeliveredNotificationsWithIdentifiers(&ids);
        }
    }

    pub fn setup_status(&self, respond: impl Fn(NotificationSetup) + 'static) {
        let completion = RcBlock::new(move |settings: NonNull<UNNotificationSettings>| {
            // SAFETY: The notification center owns these settings during the callback.
            let settings = unsafe { settings.as_ref() };
            respond(NotificationSetup::from_settings(
                settings.authorizationStatus(),
                settings.alertSetting(),
                settings.alertStyle(),
            ));
        });
        self.center
            .getNotificationSettingsWithCompletionHandler(&completion);
    }

    pub fn request_permission(&self, on_complete: impl Fn() + 'static) {
        let log_path = self.path.clone();
        let completion = RcBlock::new(move |_, error: *mut NSError| {
            // SAFETY: A non-null error is valid during this completion callback.
            if let Some(error) = unsafe { error.as_ref() } {
                log(
                    &log_path,
                    &format!("Notification permission failed: {error}"),
                );
            }
            on_complete();
        });
        self.center
            .requestAuthorizationWithOptions_completionHandler(
                UNAuthorizationOptions::Alert | UNAuthorizationOptions::Sound,
                &completion,
            );
    }

    pub fn show_local(&self, notification: &LocalNotification) -> Result<()> {
        let content = UNMutableNotificationContent::new();
        content.setTitle(&NSString::from_str(notification.title));
        content.setBody(&NSString::from_str(&notification.message));
        if notification.sound {
            content.setSound(Some(&UNNotificationSound::defaultSound()));
        }
        let image = match notification_attachment(notification.icon) {
            Ok((attachment, image)) => {
                content.setAttachments(&NSArray::from_slice(&[&*attachment]));
                Some(image)
            }
            Err(error) => {
                log(&self.path, &format!("Notification icon failed: {error:#}"));
                None
            }
        };
        if let Some(button) = notification.action {
            let category_id = format!("local-cat-{}-{}", button.action.id(), button.title);
            let exists = self
                .local_categories
                .borrow()
                .iter()
                .any(|c| c.identifier().to_string() == category_id);
            if !exists {
                let action = UNNotificationAction::actionWithIdentifier_title_options(
                    &NSString::from_str(button.action.id()),
                    &NSString::from_str(button.title),
                    UNNotificationActionOptionNone,
                );
                let actions_array = NSArray::from_slice(&[&*action]);
                let empty_intents: Retained<NSArray<NSString>> = NSArray::new();
                let category =
                    UNNotificationCategory::categoryWithIdentifier_actions_intentIdentifiers_options(
                        &NSString::from_str(&category_id),
                        &actions_array,
                        &empty_intents,
                        UNNotificationCategoryOptions::empty(),
                    );
                self.local_categories.borrow_mut().push(category);
                self.sync_categories();
            }
            content.setCategoryIdentifier(&NSString::from_str(&category_id));
        }

        let identifier = match notification.replace_tag {
            Some(tag) => format!("{LOCAL_PREFIX}{tag}"),
            None => {
                let seq = self.next_stack_id.get().wrapping_add(1);
                self.next_stack_id.set(seq);
                let id = format!("{LOCAL_PREFIX}stack-{seq}");
                self.track_stacked(&id);
                id
            }
        };
        let request = UNNotificationRequest::requestWithIdentifier_content_trigger(
            &NSString::from_str(&identifier),
            &content,
            None,
        );
        let path = self.path.clone();
        let completion = RcBlock::new(move |error: *mut NSError| {
            // Keep the source file until Notification Center has copied or moved it.
            let _image = &image;
            // SAFETY: A non-null error is valid during this completion callback.
            if let Some(error) = unsafe { error.as_ref() }
                && error.code() != UNErrorCode::NotificationsNotAllowed.0
            {
                log(&path, &format!("Notification failed: {error}"));
            }
        });
        self.center
            .addNotificationRequest_withCompletionHandler(&request, Some(&completion));
        Ok(())
    }

    pub fn show_inbound(&self, notification: &InboundNotification) -> Result<()> {
        let content = UNMutableNotificationContent::new();
        content.setTitle(&NSString::from_str(&notification.title));
        if let Some(subtitle) = &notification.subtitle {
            content.setSubtitle(&NSString::from_str(subtitle));
        }
        content.setBody(&NSString::from_str(&notification.message));
        if notification.sound {
            content.setSound(Some(&UNNotificationSound::defaultSound()));
        }
        let image_path = notification.image_path.clone();
        if let Some(path) = &image_path
            && let Some(path_str) = path.to_str()
        {
            let url = NSURL::fileURLWithPath_isDirectory(&NSString::from_str(path_str), false);
            // SAFETY: The attachment uses a valid image file URL and default options.
            match unsafe {
                UNNotificationAttachment::attachmentWithIdentifier_URL_options_error(
                    &NSString::from_str("ha-image"),
                    &url,
                    None,
                )
            } {
                Ok(attachment) => {
                    content.setAttachments(&NSArray::from_slice(&[&*attachment]));
                }
                Err(error) => {
                    log(
                        &self.path,
                        &format!("Inbound notification image attachment failed: {error}"),
                    );
                }
            }
        }
        if !notification.actions.is_empty() {
            let category_id = format!("ha-cat-{}", notification.id);
            let mut action_objs: Vec<Retained<UNNotificationAction>> = Vec::new();
            for button in &notification.actions {
                if button.reply {
                    let placeholder = button.placeholder.as_deref().unwrap_or("Type a reply...");
                    let text_action = UNTextInputNotificationAction::actionWithIdentifier_title_options_textInputButtonTitle_textInputPlaceholder(
                        &NSString::from_str(&button.id),
                        &NSString::from_str(&button.title),
                        UNNotificationActionOptionNone,
                        &NSString::from_str(&button.title),
                        &NSString::from_str(placeholder),
                    );
                    action_objs.push(text_action.into_super());
                } else {
                    let action = UNNotificationAction::actionWithIdentifier_title_options(
                        &NSString::from_str(&button.id),
                        &NSString::from_str(&button.title),
                        UNNotificationActionOptionNone,
                    );
                    action_objs.push(action);
                }
            }
            let action_refs: Vec<&UNNotificationAction> =
                action_objs.iter().map(|a| &**a).collect();
            let actions_array = NSArray::from_slice(&action_refs);
            let empty_intents: Retained<NSArray<NSString>> = NSArray::new();
            let category =
                UNNotificationCategory::categoryWithIdentifier_actions_intentIdentifiers_options(
                    &NSString::from_str(&category_id),
                    &actions_array,
                    &empty_intents,
                    UNNotificationCategoryOptions::CustomDismissAction,
                );
            {
                let mut categories = self.categories.borrow_mut();
                categories.retain(|c| c.identifier().to_string() != category_id);
                categories.push_back(category);
                while categories.len() > MAX_CATEGORIES {
                    categories.pop_front();
                }
            }
            self.sync_categories();
            content.setCategoryIdentifier(&NSString::from_str(&category_id));
        }

        let identifier = format!("{INBOUND_PREFIX}{}", notification.id);
        self.track_stacked(&identifier);
        let request = UNNotificationRequest::requestWithIdentifier_content_trigger(
            &NSString::from_str(&identifier),
            &content,
            None,
        );
        let path = self.path.clone();
        let completion = RcBlock::new(move |error: *mut NSError| {
            // SAFETY: A non-null error is valid during this completion callback.
            if let Some(error) = unsafe { error.as_ref() }
                && error.code() != UNErrorCode::NotificationsNotAllowed.0
            {
                log(&path, &format!("Inbound notification failed: {error}"));
            }
            if let Some(file) = &image_path {
                let _ = std::fs::remove_file(file);
            }
        });
        self.center
            .addNotificationRequest_withCompletionHandler(&request, Some(&completion));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::privacy::MicState;

    #[test]
    fn notification_attachment_centers_the_indicator_artwork() -> Result<()> {
        let (attachment, path) = notification_attachment(LocalIcon::Mic(MicState::Enabled, true))?;
        assert_eq!(attachment.identifier().to_string(), "local-icon");
        let decoder = png::Decoder::new(std::fs::File::open(path)?);
        let mut reader = decoder.read_info()?;
        let mut decoded = vec![0; reader.output_buffer_size()];
        let frame = reader.next_frame(&mut decoded)?;
        let size = mic_icon::SIZE as usize;
        let width = frame.width as usize;
        assert_eq!((width, frame.height as usize), (size * 2, size * 2));
        let padding = (width - size) / 2;
        let mut expected = vec![0; decoded.len()];
        let icon = mic_icon::rgba(MicState::Enabled, true);
        for (row, pixels) in icon.chunks_exact(size * 4).enumerate() {
            let start = ((row + padding) * width + padding) * 4;
            expected[start..start + pixels.len()].copy_from_slice(pixels);
        }
        assert_eq!(decoded, expected);
        Ok(())
    }

    #[test]
    fn setup_distinguishes_permission_and_desktop_banners() {
        use NotificationSetup::*;
        use UNAuthorizationStatus as Authorization;
        use UNNotificationSetting as Setting;

        for (authorization, alerts, style, expected) in [
            (
                Authorization::NotDetermined,
                Setting::Disabled,
                UNAlertStyle::None,
                Ask,
            ),
            (
                Authorization::Denied,
                Setting::Disabled,
                UNAlertStyle::None,
                Off,
            ),
            (
                Authorization::Authorized,
                Setting::Disabled,
                UNAlertStyle::Banner,
                BannersOff,
            ),
            (
                Authorization::Authorized,
                Setting::Enabled,
                UNAlertStyle::None,
                BannersOff,
            ),
            (
                Authorization::Authorized,
                Setting::Enabled,
                UNAlertStyle::Banner,
                Ready,
            ),
            (
                Authorization::Authorized,
                Setting::Enabled,
                UNAlertStyle::Alert,
                Ready,
            ),
        ] {
            assert_eq!(
                NotificationSetup::from_settings(authorization, alerts, style),
                expected
            );
        }
    }
}
