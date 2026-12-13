//! About page: the running build, the installation record, credits and links.

use any2odyssey_core::about::{
    AboutInfo, Installation, CHANGELOG_URL, CREDITS, ISSUES_URL, RELEASES_URL, REPOSITORY_URL,
};
use any2odyssey_core::theme::Palette;
use any2odyssey_core::update::UpdateState;
use any2odyssey_core::APP_NAME;
use egui::{CornerRadius, RichText, ScrollArea, Ui};

use super::theme::color;
use super::widgets::{
    display_font, drag_with_a_finger, gold_button, keep_focus_visible, PAGE_SCROLL,
};
use crate::core::Core;

pub struct AboutState {
    info: AboutInfo,
}

impl Default for AboutState {
    fn default() -> Self {
        Self::new()
    }
}

impl AboutState {
    pub fn new() -> AboutState {
        AboutState {
            // Recorded by build.rs when building from a git checkout.
            info: AboutInfo::gather(option_env!("ANY2ODYSSEY_GIT_SHA")),
        }
    }

    /// The page for facts a test supplies, instead of this process's own.
    #[cfg(test)]
    pub fn with_info(info: AboutInfo) -> AboutState {
        AboutState { info }
    }

    /// Returns true when the user pressed "Controls".
    pub fn show(&mut self, ui: &mut Ui, p: &Palette, core: &mut Core) -> bool {
        let mut back = false;
        ui.horizontal(|ui| {
            if gold_button(ui, "‹  Controls", false, p).clicked() {
                back = true;
            }
        });
        ui.add_space(6.0);
        let area = ui.available_rect_before_wrap();
        let mut panel = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(area)
                .layout(egui::Layout::top_down(egui::Align::Min)),
        );
        let info = &self.info;
        egui::Frame::NONE
            .fill(color(p.panel))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(egui::Margin::symmetric(14, 10))
            .show(&mut panel, |ui| {
                ui.set_min_size(
                    egui::vec2(area.width() - 28.0, area.height() - 20.0).max(egui::Vec2::ZERO),
                );
                ScrollArea::vertical()
                    .id_salt("about-article")
                    .auto_shrink([false, false])
                    .scroll_source(PAGE_SCROLL)
                    .show(ui, |ui| {
                        drag_with_a_finger(ui);
                        ui.set_width(ui.available_width());
                        ui.label(
                            RichText::new(format!("About {APP_NAME}"))
                                .font(display_font(22.0))
                                .color(color(p.accent)),
                        );
                        ui.add_space(14.0);
                        heading(ui, p, "THIS BUILD");
                        rows(ui, p, "about-build", &info.build_rows());
                        ui.add_space(12.0);
                        heading(ui, p, "UPDATES");
                        body(ui, &core.update.summary());
                        if let UpdateState::Available(release) = &core.update {
                            if let Some(published) = &release.published_at {
                                body(ui, &format!("Published {published}."));
                            }
                            if !release.notes.is_empty() {
                                ui.add_space(4.0);
                                ui.label(
                                    RichText::new(&release.notes)
                                        .size(13.0)
                                        .color(color(p.muted)),
                                );
                            }
                        }
                        ui.add_space(6.0);
                        // Borrowed, not copied at every frame (the notes are
                        // part of it); the check is asked for once the row
                        // has let the release go.
                        let available = core.update.available();
                        let checking = core.update == UpdateState::Checking;
                        let mut check_now = false;
                        ui.horizontal_wrapped(|ui| {
                            ui.add_enabled_ui(!checking, |ui| {
                                check_now = gold_button(ui, "Check now", false, p).clicked();
                            });
                            if let Some(release) = available {
                                if gold_button(ui, "Open release page", true, p).clicked() {
                                    crate::core::open_release_url(&release.page_url);
                                }
                                // The setup program where the release has one (0.9.4 and later);
                                // the ZIP package, which it carries, stays on the release page.
                                if let Some(setup) = &release.setup_url {
                                    if gold_button(ui, "Download installer", false, p).clicked() {
                                        crate::core::open_release_url(setup);
                                    }
                                } else if let Some(zip) = &release.zip_url {
                                    if gold_button(ui, "Download package", false, p).clicked() {
                                        crate::core::open_release_url(zip);
                                    }
                                }
                            }
                        });
                        if check_now {
                            core.check_updates();
                        }
                        let mut automatic = core.prefs.check_updates;
                        if ui
                            .checkbox(&mut automatic, "Check for updates automatically once a day")
                            .changed()
                        {
                            core.prefs.check_updates = automatic;
                            core.save_preferences();
                        }
                        ui.add_space(12.0);
                        heading(ui, p, "INSTALLATION");
                        match info.installation() {
                            Installation::Installed(install) => {
                                rows(ui, p, "about-install", &install)
                            }
                            Installation::NotInstalled => {
                                body(ui, "Not installed by the Any2Odyssey installer; running from the folder shown above. The setup program or Install.cmd records an installation here.");
                            }
                            Installation::Unreadable(error) => {
                                body(ui, &format!("The installation record could not be read: {error}"));
                            }
                        }
                        ui.add_space(12.0);
                        heading(ui, p, "CREDITS AND LICENSE");
                        body(ui, CREDITS);
                        ui.add_space(12.0);
                        heading(ui, p, "LINKS");
                        for (label, url) in [
                            ("Project page", REPOSITORY_URL),
                            ("Releases", RELEASES_URL),
                            ("Changelog", CHANGELOG_URL),
                            ("Report a problem", ISSUES_URL),
                        ] {
                            ui.hyperlink_to(label, url);
                        }
                        keep_focus_visible(ui);
                    });
            });
        ui.advance_cursor_after_rect(area);
        back
    }
}

fn heading(ui: &mut Ui, p: &Palette, text: &str) {
    ui.label(RichText::new(text).strong().color(color(p.border)));
    ui.add_space(4.0);
}

fn body(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).size(14.0));
}

/// Room kept for the label column when sizing the value column.
const ROW_LABEL_WIDTH: f32 = 150.0;

fn rows(ui: &mut Ui, p: &Palette, id: &str, rows: &[(String, String)]) {
    // A grid wraps its cells only when it has a finite column width; without
    // one a long folder (a deep profile path, a portable copy) ran out of
    // the window and widened everything laid out below it.
    let value_width = (ui.available_width() - ROW_LABEL_WIDTH - 18.0).max(120.0);
    egui::Grid::new(id)
        .num_columns(2)
        .spacing([18.0, 6.0])
        .max_col_width(value_width)
        .show(ui, |ui| {
            for (label, value) in rows {
                ui.label(RichText::new(label).color(color(p.muted)).size(14.0));
                ui.label(RichText::new(value).size(14.0));
                ui.end_row();
            }
        });
}
