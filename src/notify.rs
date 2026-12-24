//! Abstract Windows notification layer.
//!
//! Business logic (chat, room events, updates, system alerts) emits semantic `NotifyKind`
//! events through `NotificationCenter`. Only when the main window is NOT in the foreground
//! will the underlying `Notifier` backend pop up a native Windows notification.

use crate::tray::TrayHandle;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotifyKind {
    ChatMessage { sender: String, text: String },
    PeerJoined { name: String },
    PeerLeft { name: String },
    Kicked { reason: String },
    UpdateAvailable { version: String },
    System { title: String, body: String },
}

/// Platform-agnostic notification backend interface.
pub trait Notifier: Send + Sync {
    fn send(&self, title: &str, body: &str);
}

/// Native Windows notification backend backed by the app's system tray icon (`Shell_NotifyIconW`).
pub struct WindowsTrayNotifier {
    tray: TrayHandle,
}

impl WindowsTrayNotifier {
    pub fn new(tray: TrayHandle) -> Self {
        Self { tray }
    }
}

impl Notifier for WindowsTrayNotifier {
    fn send(&self, title: &str, body: &str) {
        self.tray.show_notification(title, body);
    }
}

pub struct NotificationCenter {
    backend: Box<dyn Notifier>,
}

impl NotificationCenter {
    pub fn new(backend: Box<dyn Notifier>) -> Self {
        Self { backend }
    }

    pub fn windows_tray(tray: TrayHandle) -> Self {
        Self::new(Box::new(WindowsTrayNotifier::new(tray)))
    }

    /// Formats a semantic notification into `(title, body)` with safe Windows toast length bounds.
    pub fn format(kind: &NotifyKind) -> (String, String) {
        match kind {
            NotifyKind::ChatMessage { sender, text } => (
                truncate_chars(&format!("聊天室 · {sender}"), 60),
                truncate_chars(text, 200),
            ),
            NotifyKind::PeerJoined { name } => (
                "oneTable 房间提醒".to_string(),
                truncate_chars(&format!("{name} 加入了房间"), 200),
            ),
            NotifyKind::PeerLeft { name } => (
                "oneTable 房间提醒".to_string(),
                truncate_chars(&format!("{name} 离开了房间"), 200),
            ),
            NotifyKind::Kicked { reason } => (
                "oneTable 房间提醒".to_string(),
                truncate_chars(reason, 200),
            ),
            NotifyKind::UpdateAvailable { version } => (
                "oneTable 发现新版本".to_string(),
                truncate_chars(&format!("v{version} 已发布，点击软件即可更新"), 200),
            ),
            NotifyKind::System { title, body } => (
                truncate_chars(title, 60),
                truncate_chars(body, 200),
            ),
        }
    }

    /// Sends a Windows notification ONLY when the app is not currently in the foreground.
    pub fn notify_if_background(&self, is_foreground: bool, kind: NotifyKind) {
        if is_foreground {
            return;
        }
        let (title, body) = Self::format(&kind);
        self.backend.send(&title, &body);
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        let mut out: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    struct MockNotifier {
        sent: Arc<Mutex<Vec<(String, String)>>>,
    }

    impl Notifier for MockNotifier {
        fn send(&self, title: &str, body: &str) {
            self.sent
                .lock()
                .unwrap()
                .push((title.to_string(), body.to_string()));
        }
    }

    #[test]
    fn suppresses_notifications_when_foreground() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let center = NotificationCenter::new(Box::new(MockNotifier {
            sent: Arc::clone(&sent),
        }));
        center.notify_if_background(
            true,
            NotifyKind::ChatMessage {
                sender: "Alice".into(),
                text: "hello".into(),
            },
        );
        assert!(sent.lock().unwrap().is_empty());

        center.notify_if_background(
            false,
            NotifyKind::ChatMessage {
                sender: "Alice".into(),
                text: "hello".into(),
            },
        );
        let items = sent.lock().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].0, "聊天室 · Alice");
        assert_eq!(items[0].1, "hello");
    }
}
