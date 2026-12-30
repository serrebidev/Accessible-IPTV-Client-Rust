//! The Linux tray icon as a `StatusNotifierItem`.
//!
//! wx's `TaskBarIcon` on Linux is a `GtkStatusIcon`: an `XEmbed` plug in the
//! notification area. Panels expose that plug to assistive technology
//! as a nameless icon with no action, so a screen-reader user can focus
//! it but cannot press Enter on it or open its context menu from the
//! keyboard; apps that work there (Telegram, Discord) register a
//! `StatusNotifierItem`, which the panel shows as a named button whose
//! click action sends Activate. This module registers the same
//! protocol through ksni and reports every request over a channel; a
//! UI timer drains it and does the window work on the UI thread. When
//! no `StatusNotifier` host is running, `spawn` returns None and the wx
//! icon stays the tray.

use std::sync::mpsc::{Receiver, Sender};

/// What the tray asked for, drained by the UI timer. The caller maps
/// each command onto its existing tray-menu dispatch id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayCommand {
    Restore,
    ShowPlayer,
    PlayPause,
    Stop,
    Cast,
    StopRecording,
    Exit,
}

/// Menu words, translated by the caller at startup.
pub struct Labels {
    pub restore: String,
    pub show_player: String,
    pub play_pause: String,
    pub stop: String,
    pub cast: String,
    pub stop_recording: String,
    pub exit: String,
}

struct Inner {
    labels: Labels,
    loaded: bool,
    recording: bool,
    commands: Sender<TrayCommand>,
}

fn pixmap() -> Vec<ksni::Icon> {
    // A plain dark square, the same placeholder artwork idea as the
    // wx tray bitmap, as ARGB.
    let mut data = Vec::with_capacity(16 * 16 * 4);
    for _ in 0..16 * 16 {
        data.extend_from_slice(&[255, 30, 30, 30]);
    }
    vec![ksni::Icon {
        width: 16,
        height: 16,
        data,
    }]
}

impl ksni::Tray for Inner {
    fn id(&self) -> String {
        "accessible-iptv".into()
    }

    fn title(&self) -> String {
        "Accessible IPTV Client".into()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        pixmap()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            icon_name: String::new(),
            icon_pixmap: pixmap(),
            title: "Accessible IPTV Client".into(),
            description: "Accessible IPTV Client".into(),
        }
    }

    fn activate(&mut self, _x: i32, _y: i32, _xdg_token: Option<String>) {
        let _ = self.commands.send(TrayCommand::Restore);
    }

    fn secondary_activate(&mut self, _x: i32, _y: i32, _xdg_token: Option<String>) {
        let _ = self.commands.send(TrayCommand::Restore);
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::StandardItem;
        fn item(label: String, command: TrayCommand, enabled: bool) -> ksni::MenuItem<Inner> {
            StandardItem {
                label,
                enabled,
                activate: Box::new(move |tray: &mut Inner, _xdg_token| {
                    let _ = tray.commands.send(command);
                }),
                ..Default::default()
            }
            .into()
        }
        // Flat, where the wx menu nests the transport under Player
        // Controls: every command stays one press from the top.
        let mut items = vec![
            item(self.labels.restore.clone(), TrayCommand::Restore, true),
            ksni::MenuItem::Separator,
            item(
                self.labels.show_player.clone(),
                TrayCommand::ShowPlayer,
                self.loaded,
            ),
            item(
                self.labels.play_pause.clone(),
                TrayCommand::PlayPause,
                self.loaded,
            ),
            item(self.labels.stop.clone(), TrayCommand::Stop, self.loaded),
            item(self.labels.cast.clone(), TrayCommand::Cast, self.loaded),
        ];
        if self.recording {
            items.push(ksni::MenuItem::Separator);
            items.push(item(
                self.labels.stop_recording.clone(),
                TrayCommand::StopRecording,
                true,
            ));
        }
        items.push(ksni::MenuItem::Separator);
        items.push(item(self.labels.exit.clone(), TrayCommand::Exit, true));
        items
    }
}

/// The live tray: dropping the handle alone does not remove the icon,
/// so `shutdown` is called on exit.
pub struct LinuxTray {
    handle: ksni::blocking::Handle<Inner>,
    pub commands: Receiver<TrayCommand>,
}

impl LinuxTray {
    #[allow(dead_code)]
    pub fn shutdown(&self) {
        let _ = self.handle.shutdown();
    }

    pub fn set_state(&self, loaded: bool, recording: bool) {
        self.handle.update(|tray| {
            tray.loaded = loaded;
            tray.recording = recording;
        });
    }
}

/// Registers the `StatusNotifierItem`; None when the desktop has no SNI
/// host, leaving the wx tray icon as the fallback.
pub fn spawn(labels: Labels) -> Option<LinuxTray> {
    use ksni::blocking::TrayMethods as _;
    let (sender, receiver) = std::sync::mpsc::channel();
    let tray = Inner {
        labels,
        loaded: false,
        recording: false,
        commands: sender,
    };
    let handle = tray.spawn().ok()?;
    Some(LinuxTray {
        handle,
        commands: receiver,
    })
}
