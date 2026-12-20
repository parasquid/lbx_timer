//! The window's layouts and the widgets they share.

mod clock;
mod details;
mod dialogs;
mod history;
mod mini;
mod report;
mod timers;
mod widgets;

use super::metrics::*;
use super::{App, Message};
use iced::widget::{
    button, column, container, opaque, responsive, row, scrollable, stack, text, text_input,
    tooltip, Id, Space,
};
use iced::{Element, Length};
use lbx_timer::provider::HubstaffStatus;
use lbx_timer::sync_client::SyncConfig;

impl App {
    pub(crate) fn view(&self) -> Element<'_, Message> {
        if let Some(error) = &self.startup_error {
            return container(
                column![
                    text("LBX Timer could not start").size(TEXT_ERROR_TITLE),
                    text(error).width(Length::Fill),
                    text("Choose a different path with: lbx-timer --db /path/to/timer.sqlite3"),
                ]
                .spacing(SPACE_2XL)
                .width(Length::Fill),
            )
            .padding(PAD_ERROR_PAGE)
            .width(Length::Fill)
            .height(Length::Fill)
            .center_x(Length::Fill)
            .center_y(Length::Fill)
            .into();
        }

        if self.settings_open {
            return self.settings_page();
        }

        if self.mini_mode {
            return self.mini_layout();
        }

        let layout = responsive(move |size| {
            if size.width >= WIDE_BREAKPOINT {
                self.wide_layout()
            } else {
                self.narrow_layout()
            }
        });

        container(stack([
            layout.into(),
            self.status_banner(),
            self.resume_confirmation(),
            self.timer_move_confirmation(),
            self.session_report(),
        ]))
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    }

    pub(crate) fn title_bar(&self) -> Element<'_, Message> {
        let mut title = row![
            text("LBX Timer").size(TEXT_APP_TITLE),
            Space::new().width(Length::Fill),
        ];
        if self.sync_controls_visible() {
            let status = tooltip(
                container(
                    text(&self.sync_status)
                        .size(TEXT_SMALL)
                        .wrapping(iced::widget::text::Wrapping::None),
                )
                .id(Id::new("sync-status"))
                .padding([SPACE_XS, SPACE_S]),
                container(
                    text(self.sync_status_detail())
                        .size(TEXT_SMALL)
                        .width(Length::Fill)
                        .wrapping(iced::widget::text::Wrapping::WordOrGlyph),
                )
                .padding([SPACE_XS, SPACE_S]),
                tooltip::Position::Bottom,
            );
            title = title.push(status);
        }
        title = title.push(
            container(
                button("Settings")
                    .on_press(Message::OpenSettings)
                    .style(button::secondary)
                    .height(Length::Fixed(SMALL_BUTTON_HEIGHT)),
            )
            .id(Id::new("settings-button")),
        );
        container(
            title
                .push(self.hubstaff_badge(false))
                .spacing(SPACE_S)
                .height(Length::Fixed(TITLE_BAR_HEIGHT))
                .align_y(iced::Alignment::Center),
        )
        .id(Id::new("title-bar"))
        .width(Length::Fill)
        .into()
    }

    pub(crate) fn settings_page(&self) -> Element<'_, Message> {
        let normalized_url = SyncConfig::for_personal_workspace(&self.settings_server_url)
            .ok()
            .map(|config| config.server_url);
        let can_save = self.sync_config.is_none()
            && self.settings_test_succeeded
            && !self.settings_test_pending
            && normalized_url.as_deref() == self.settings_tested_url.as_deref()
            && !(self.explicit_database && self.sync_config.is_none());
        let test_label = if self.settings_test_pending {
            "Testing…"
        } else {
            "Test connection"
        };
        let scope_note = if self.explicit_database && self.sync_config.is_none() {
            Some("This window uses an alternate database. Configure sync from the default database to keep its settings separate.")
        } else {
            None
        };
        let sharing_note = text("Sync uploads your full timer history, including session times, timer names, notes, and events. Anyone who can reach this server can read or change your timer history.")
            .size(TEXT_BODY)
            .width(Length::Fill)
            .wrapping(iced::widget::text::Wrapping::Word);

        let sync_section: Element<'_, Message> = if let Some(config) = self.sync_config.as_ref() {
            let (status, action) = self
                .sync_guidance()
                .unwrap_or_else(|| ("Sync is ready.".into(), None));
            let action: Element<'_, Message> = match action {
                Some((label, message)) => container(
                    button(label)
                        .style(button::secondary)
                        .on_press(message)
                        .height(Length::Fixed(SMALL_BUTTON_HEIGHT)),
                )
                .id(Id::new("settings-sync-action"))
                .into(),
                None => Space::new().into(),
            };
            column![
                text("Sync is enabled").size(TEXT_TITLE),
                text(format!("Server: {}", config.server_url))
                    .size(TEXT_BODY)
                    .width(Length::Fill)
                    .wrapping(iced::widget::text::Wrapping::Word),
                row![
                    text(status)
                        .size(TEXT_BODY)
                        .width(Length::Fill)
                        .wrapping(iced::widget::text::Wrapping::Word),
                    action,
                ]
                .spacing(SPACE_M)
                .align_y(iced::Alignment::Center),
            ]
            .spacing(SPACE_L)
            .width(Length::Fill)
            .into()
        } else if let Some(config) = self.saved_sync_config.as_ref() {
            column![
                text("Sync is saved for the next restart.").size(TEXT_TITLE),
                text(format!("Server: {}", config.server_url))
                    .size(TEXT_BODY)
                    .width(Length::Fill)
                    .wrapping(iced::widget::text::Wrapping::Word),
                text("Your current local session stays on this computer. Finish or close it, then restart LBX Timer to connect.")
                    .size(TEXT_BODY)
                    .width(Length::Fill)
                    .wrapping(iced::widget::text::Wrapping::Word),
            ]
            .spacing(SPACE_L)
            .width(Length::Fill)
            .into()
        } else {
            let result_status = match (
                self.settings_test_pending,
                self.settings_test_succeeded,
                self.settings_status.as_deref(),
            ) {
                (true, _, _) => "Testing the server connection…".to_owned(),
                (_, true, Some(status)) => status.to_owned(),
                (_, false, Some(error)) => format!(
                    "Connection failed: {error}. Your timer history has not been uploaded. Test again after checking the server address."
                ),
                _ => "Test the connection before saving.".to_owned(),
            };
            column![
                text("Sync is off").size(TEXT_TITLE),
                text("PocketBase server URL").size(TEXT_BODY),
                text_input("https://your-pocketbase-server", &self.settings_server_url)
                    .id(Id::new("sync-server-url"))
                    .on_input(Message::SettingsServerChanged)
                    .padding(PAD_INPUT)
                    .width(Length::Fill),
                row![
                    container(
                        button(test_label)
                            .style(button::secondary)
                            .on_press_maybe(
                                (!self.settings_test_pending)
                                    .then_some(Message::TestSettingsConnection)
                            )
                            .height(Length::Fixed(SMALL_BUTTON_HEIGHT))
                    )
                    .id(Id::new("test-sync-connection")),
                    text(result_status)
                        .size(TEXT_SMALL)
                        .width(Length::Fill)
                        .wrapping(iced::widget::text::Wrapping::Word),
                ]
                .spacing(SPACE_M)
                .align_y(iced::Alignment::Center),
                scope_note.map(|note| {
                    text(note)
                        .size(TEXT_SMALL)
                        .width(Length::Fill)
                        .wrapping(iced::widget::text::Wrapping::Word)
                }),
                container(
                    button("Save & Enable sync")
                        .style(button::primary)
                        .on_press_maybe(can_save.then_some(Message::SaveEnableSync))
                        .height(Length::Fixed(BUTTON_HEIGHT))
                )
                .id(Id::new("save-enable-sync")),
            ]
            .spacing(SPACE_L)
            .width(Length::Fill)
            .into()
        };
        container(
            column![
                row![
                    container(text("Settings").size(TEXT_HEADING)).id(Id::new("settings-title")),
                    Space::new().width(Length::Fill),
                    container(
                        button("Back")
                            .style(button::secondary)
                            .on_press(Message::CloseSettings)
                            .height(Length::Fixed(SMALL_BUTTON_HEIGHT))
                    )
                    .id(Id::new("settings-back")),
                ]
                .align_y(iced::Alignment::Center),
                text("Sync").size(TEXT_TITLE),
                sync_section,
                sharing_note,
                container(text(format!("Version {}", env!("CARGO_PKG_VERSION"))).size(TEXT_SMALL))
                    .id(Id::new("settings-version")),
            ]
            .spacing(SPACE_L)
            .width(Length::Fill),
        )
        .id(Id::new("settings-page"))
        .padding(PAD_PAGE)
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    }

    fn hubstaff_badge(&self, show_project: bool) -> Element<'_, Message> {
        let Some(status) = self.hubstaff_status() else {
            return Space::new().into();
        };
        let (mut label, mut detail) = match status {
            HubstaffStatus::Checking => (
                "Hubstaff · Checking".to_owned(),
                "Waiting for Hubstaff's local readiness and tracking status.".to_owned(),
            ),
            HubstaffStatus::Tracking { project } => (
                format!(
                    "Hubstaff · Tracking · {}",
                    compact_project(project.as_deref())
                ),
                format!(
                    "Hubstaff reports tracking is active for {}.",
                    project.as_deref().unwrap_or("an unnamed project")
                ),
            ),
            HubstaffStatus::Stopped { project } => (
                format!(
                    "Hubstaff · Stopped · {}",
                    compact_project(project.as_deref())
                ),
                format!(
                    "Hubstaff reports tracking stopped{}.",
                    project
                        .as_deref()
                        .map(|project| format!(" for {project}"))
                        .unwrap_or_default()
                ),
            ),
            HubstaffStatus::Unavailable { reason } => (
                "Hubstaff · Unavailable".to_owned(),
                format!("Hubstaff status is unavailable: {reason}"),
            ),
        };
        if !show_project {
            label = match status {
                HubstaffStatus::Tracking { .. } => "Hubstaff · Tracking",
                HubstaffStatus::Stopped { .. } => "Hubstaff · Stopped",
                HubstaffStatus::Checking => "Hubstaff · Checking",
                HubstaffStatus::Unavailable { .. } => "Hubstaff · Unavailable",
            }
            .to_owned();
        }
        if let Some(verification) = self.verification_label(None) {
            let connection = match status {
                HubstaffStatus::Tracking { .. } => "Tracking",
                HubstaffStatus::Stopped { .. } => "Stopped",
                HubstaffStatus::Checking => "Checking",
                HubstaffStatus::Unavailable { .. } => "Offline",
            };
            label = if matches!(status, HubstaffStatus::Unavailable { .. }) {
                format!("Hubstaff · {verification}")
            } else {
                format!("Hubstaff · {connection} · {verification}")
            };
            detail.push_str(" Some locally counted time is awaiting Hubstaff evidence. Verification and corrections run automatically; see Details for the interval and result.");
        }
        tooltip(
            container(
                text(label)
                    .size(TEXT_SMALL)
                    .wrapping(iced::widget::text::Wrapping::None),
            )
            .id(Id::new("hubstaff-status"))
            .padding([SPACE_XS, SPACE_S])
            .center_y(Length::Fill),
            container(
                text(detail)
                    .size(TEXT_SMALL)
                    .width(Length::Fill)
                    .wrapping(iced::widget::text::Wrapping::WordOrGlyph),
            )
            .padding([SPACE_S, SPACE_M])
            .width(Length::Fixed(300.0)),
            tooltip::Position::Bottom,
        )
        .delay(TOOLTIP_DELAY)
        .into()
    }

    /// One centered column. Details and History are collapsed behind
    /// disclosures so the clock and timers stay on screen.
    pub(crate) fn narrow_layout(&self) -> Element<'_, Message> {
        let mut body = column![
            self.title_bar(),
            self.active_panel(),
            self.timers_panel(),
            self.disclosure(
                "Details",
                self.details_expanded,
                Message::ToggleDetails,
                "details-disclosure"
            ),
        ]
        .spacing(SPACE_XL)
        .width(Length::Fill)
        .max_width(NARROW_MAX_WIDTH);
        if self.details_expanded {
            body = body.push(self.details_panel());
        }
        body = body.push(self.disclosure(
            "History",
            self.history_expanded,
            Message::ToggleHistory,
            "history-disclosure",
        ));
        if self.history_expanded {
            body = body.push(self.history_panel(Length::Fixed(HISTORY_LIST_HEIGHT)));
        }
        scrollable(
            container(body)
                .padding(PAD_PAGE)
                .width(Length::Fill)
                .center_x(Length::Fill),
        )
        .id(Id::new("root-scroll"))
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    }

    /// Two panes: the clock and timers on the left; Details and History
    /// always open on the right, since there is room for them. The right pane
    /// is exactly the window's height: Details takes its natural height and
    /// History fills the rest, scrolling inside. The left pane scrolls on its
    /// own if the window is too short for it.
    pub(crate) fn wide_layout(&self) -> Element<'_, Message> {
        let left = scrollable(
            column![self.title_bar(), self.active_panel(), self.timers_panel()].spacing(SPACE_XL),
        )
        .id(Id::new("root-scroll"))
        .width(Length::FillPortion(5))
        .height(Length::Fill);
        let right = column![
            container(text("Details").size(TEXT_HEADING))
                .height(Length::Fixed(TITLE_BAR_HEIGHT))
                .center_y(Length::Fixed(TITLE_BAR_HEIGHT)),
            self.details_panel(),
            text("History").size(TEXT_HEADING),
            self.history_panel(Length::Fill),
        ]
        .spacing(SPACE_XL)
        .width(Length::FillPortion(6))
        .height(Length::Fill);
        container(
            container(row![left, right].spacing(SPACE_3XL))
                .width(Length::Fill)
                .max_width(WIDE_MAX_WIDTH)
                .height(Length::Fill),
        )
        .id(Id::new("wide-layout"))
        .padding(PAD_PAGE)
        .width(Length::Fill)
        .height(Length::Fill)
        .center_x(Length::Fill)
        .into()
    }

    pub(crate) fn status_banner(&self) -> Element<'_, Message> {
        let Some(message) = self.error_message.as_deref().or(self.notice.as_deref()) else {
            return widgets::nothing();
        };

        // Errors clear on the next successful action; only a notice (shown
        // when there is no error) can be dismissed.
        let dismiss: Element<'_, Message> = if self.error_message.is_none() {
            button("Dismiss")
                .on_press(Message::DismissNotice)
                .height(Length::Fixed(DIALOG_BUTTON_HEIGHT))
                .into()
        } else {
            Space::new().into()
        };
        let content = row![
            text(message)
                .width(Length::Fill)
                .height(Length::Fill)
                .wrapping(iced::widget::text::Wrapping::Word),
            dismiss,
        ]
        .spacing(SPACE_XL)
        .align_y(iced::Alignment::Center);

        opaque(
            container(content)
                .id(Id::new("status-banner"))
                .padding(PAD_PANEL)
                .width(Length::Fill)
                .height(Length::Fixed(STATUS_OVERLAY_HEIGHT))
                .style(container::rounded_box),
        )
    }

    pub(crate) fn disclosure(
        &self,
        label: &'static str,
        expanded: bool,
        message: Message,
        id: &'static str,
    ) -> Element<'_, Message> {
        container(
            button(row![
                text(label),
                Space::new().width(Length::Fill),
                text(if expanded { "▴" } else { "▾" })
            ])
            .on_press(message)
            .style(button::secondary)
            .width(Length::Fill)
            .height(Length::Fixed(DISCLOSURE_HEIGHT)),
        )
        .id(Id::new(id))
        .width(Length::Fill)
        .height(Length::Fixed(DISCLOSURE_HEIGHT))
        .into()
    }
}

fn compact_project(project: Option<&str>) -> String {
    let Some(project) = project else {
        return "No project".to_owned();
    };
    let mut chars = project.chars();
    let compact: String = chars.by_ref().take(15).collect();
    if chars.next().is_some() {
        format!("{compact}…")
    } else {
        compact
    }
}
