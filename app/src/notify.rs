//! Windows toast notifications. The installer gives the Start menu shortcut the
//! same AppUserModelID, which Windows requires before it shows a toast.

use std::sync::mpsc::Sender;

use windows::core::HSTRING;
use windows::Data::Xml::Dom::XmlDocument;
use windows::Foundation::TypedEventHandler;
use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};
use windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;

pub const APP_USER_MODEL_ID: &str = "SuperBooster.Audio";

pub fn register_app_id() {
    unsafe {
        let _ = SetCurrentProcessExplicitAppUserModelID(&HSTRING::from(APP_USER_MODEL_ID));
    }
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// Shows a toast. `clicked` (if any) receives `tag` when the user clicks it.
/// Returns false when Windows refused (for example, no Start menu shortcut).
pub fn show(title: &str, body: &str, tag: &'static str, clicked: Option<Sender<&'static str>>) -> bool {
    let xml = format!(
        "<toast><visual><binding template=\"ToastGeneric\"><text>{}</text><text>{}</text></binding></visual></toast>",
        escape(title),
        escape(body)
    );
    let result = (|| -> windows::core::Result<()> {
        let doc = XmlDocument::new()?;
        doc.LoadXml(&HSTRING::from(xml))?;
        let toast = ToastNotification::CreateToastNotification(&doc)?;
        if let Some(tx) = clicked {
            toast.Activated(&TypedEventHandler::new(move |_, _| {
                let _ = tx.send(tag);
                Ok(())
            }))?;
        }
        ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(APP_USER_MODEL_ID))?.Show(&toast)
    })();
    result.is_ok()
}
