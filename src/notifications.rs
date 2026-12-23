use egui::{Color32, RichText};
use std::collections::VecDeque;
use std::time::Instant;

#[derive(Debug, Clone, Copy)]
pub enum NotificationType {
    Info,
    Success,
    // Warning,
    Error,
}

#[derive(Debug, Clone)]
pub struct Notification {
    pub id: usize,
    pub message: String,
    pub kind: NotificationType,
    pub created_at: Instant,
    pub duration_secs: f32,
}

impl Notification {
    pub fn new(message: String, kind: NotificationType) -> Self {
        Self {
            id: 0, // Will be set by the manager
            message,
            kind,
            created_at: Instant::now(),
            duration_secs: match kind {
                NotificationType::Error => 8.0,
                // NotificationType::Warning => 6.0,
                NotificationType::Success => 4.0,
                NotificationType::Info => 3.0,
            },
        }
    }

    /*
    pub fn with_duration(mut self, duration_secs: f32) -> Self {
        self.duration_secs = duration_secs;
        self
    } */

    pub fn is_expired(&self) -> bool {
        self.created_at.elapsed().as_secs_f32() > self.duration_secs
    }

    pub fn get_color(&self) -> Color32 {
        match self.kind {
            NotificationType::Info => Color32::LIGHT_BLUE,
            NotificationType::Success => Color32::LIGHT_GREEN,
            // NotificationType::Warning => Color32::from_rgb(255, 165, 0), // Orange
            NotificationType::Error => Color32::LIGHT_RED,
        }
    }

    pub fn get_icon(&self) -> &'static str {
        match self.kind {
            NotificationType::Info => "ℹ️",
            NotificationType::Success => "✅",
            // NotificationType::Warning => "⚠️",
            NotificationType::Error => "❌",
        }
    }
}

pub struct NotificationManager {
    notifications: VecDeque<Notification>,
    next_id: usize,
    max_notifications: usize,
}

impl Default for NotificationManager {
    fn default() -> Self {
        Self {
            notifications: VecDeque::new(),
            next_id: 1,
            max_notifications: 5,
        }
    }
}

impl NotificationManager {
    pub fn add_notification(&mut self, mut notification: Notification) {
        notification.id = self.next_id;
        self.next_id += 1;

        // Remove oldest if we exceed max
        if self.notifications.len() >= self.max_notifications {
            self.notifications.pop_front();
        }

        self.notifications.push_back(notification);
    }

    pub fn add_info(&mut self, message: impl Into<String>) {
        let notification = Notification::new(message.into(), NotificationType::Info);
        self.add_notification(notification);
    }

    pub fn add_success(&mut self, message: impl Into<String>) {
        let notification = Notification::new(message.into(), NotificationType::Success);
        self.add_notification(notification);
    }

    /*
    pub fn add_warning(&mut self, message: impl Into<String>) {
        let notification = Notification::new(message.into(), NotificationType::Warning);
        self.add_notification(notification);
    } */

    pub fn add_error(&mut self, message: impl Into<String>) {
        let notification = Notification::new(message.into(), NotificationType::Error);
        self.add_notification(notification);
    }

    pub fn remove_notification(&mut self, id: usize) {
        self.notifications.retain(|n| n.id != id);
    }

    pub fn update(&mut self) {
        // Remove expired notifications
        self.notifications.retain(|n| !n.is_expired());
    }

    pub fn ui(&mut self, ctx: &egui::Context) {
        let mut to_remove = Vec::new();

        // Show notifications in top-right corner
        egui::Area::new(egui::Id::unique("notifications"))
            .anchor(egui::Align2::RIGHT_TOP, egui::vec2(-20.0, 20.0))
            .show(ctx, |ui| {
                ui.set_max_width(350.0);

                for notification in &self.notifications {
                    if Self::render_notification(ui, notification) {
                        to_remove.push(notification.id);
                    }
                }
            });

        // Remove clicked notifications
        for id in to_remove {
            self.remove_notification(id);
        }
    }

    /// Renders one notification and returns whether its dismiss button was clicked.
    fn render_notification(ui: &mut egui::Ui, notification: &Notification) -> bool {
        let color = notification.get_color();
        let icon = notification.get_icon();

        let frame = egui::Frame::default()
            .fill(color.gamma_multiply(0.1))
            .stroke(egui::Stroke::new(1.0, color))
            .corner_radius(8.0)
            .inner_margin(12.0)
            .shadow(egui::epaint::Shadow {
                offset: [2, 4],
                blur: 8,
                spread: 0,
                color: Color32::from_black_alpha(50),
            });

        let mut dismissed = false;
        frame.show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(icon).size(16.0));
                ui.vertical(|ui| {
                    ui.label(RichText::new(&notification.message).color(color).strong());

                    // Show time remaining as a progress bar
                    let elapsed = notification.created_at.elapsed().as_secs_f32();
                    let progress = 1.0 - (elapsed / notification.duration_secs).clamp(0.0, 1.0);

                    let progress_bar = egui::ProgressBar::new(progress)
                        .desired_width(250.0)
                        .desired_height(3.0)
                        .fill(color.gamma_multiply(0.8));

                    ui.add(progress_bar);
                });

                ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                    dismissed = ui.small_button("✖").on_hover_text("Dismiss").clicked();
                });
            });
        });
        dismissed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_frame(ctx: &egui::Context, manager: &mut NotificationManager, events: Vec<egui::Event>) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            events,
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| manager.ui(ui.ctx()));
        output.textures_delta.clear();
    }

    #[test]
    fn clicking_dismiss_button_removes_notification() {
        let ctx = egui::Context::default();
        let mut manager = NotificationManager::default();
        manager.add_error("boom");

        // Let the area lay itself out so its rect is known.
        for _ in 0..3 {
            run_frame(&ctx, &mut manager, vec![]);
        }
        let area = ctx.memory(|m| m.area_rect(egui::Id::unique("notifications")));
        assert!(area.is_some(), "notification area was not laid out");
        let area = area.unwrap_or(egui::Rect::NOTHING);
        // The ✖ button sits in the top-right corner, inside the frame's 12 px inner margin.
        let pos = egui::pos2(area.right() - 12.0 - 6.0, area.top() + 12.0 + 6.0);

        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::default(),
        };
        run_frame(&ctx, &mut manager, vec![egui::Event::PointerMoved(pos)]);
        run_frame(&ctx, &mut manager, vec![button(true)]);
        run_frame(&ctx, &mut manager, vec![button(false)]);
        run_frame(&ctx, &mut manager, vec![]);

        assert!(
            manager.notifications.is_empty(),
            "notification still shown after clicking ✖"
        );
    }
}
