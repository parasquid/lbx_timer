//! A focused clock and timer picker for the same live session.

use crate::app::format::{compact_row_title, format_decimal_hours, format_duration};
use crate::app::metrics::*;
use crate::app::{App, Message};
use iced::widget::{button, column, container, row, scrollable, text, Id, Space};
use iced::{Element, Font, Length};
use lbx_timer::{Timer, TimerState};

fn timer_label(timer: &Timer) -> String {
    let name = compact_row_title(&timer.label());
    if timer.state == TimerState::Running {
        format!("{name} · Running")
    } else {
        name
    }
}

impl App {
    pub(super) fn mini_layout(&self) -> Element<'_, Message> {
        let header = row![
            self.hubstaff_badge(false),
            self.sync_controls_visible().then(|| {
                container(text(&self.sync_status).size(TEXT_SMALL)).id(Id::new("mini-sync-status"))
            }),
            Space::new().width(Length::Fill),
            button(text("Full view").size(TEXT_DEFAULT))
                .style(button::secondary)
                .on_press(Message::ExitMiniMode),
        ]
        .height(Length::Fixed(SMALL_BUTTON_HEIGHT))
        .align_y(iced::Alignment::Center);

        let clock = self.mini_clock();
        container(
            column![
                header,
                scrollable(column![clock, self.status_banner()].spacing(SPACE_M))
                    .height(Length::Fill),
            ]
            .spacing(SPACE_L),
        )
        .id(Id::new("mini-layout"))
        .padding(PAD_PANEL)
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    }

    fn mini_clock(&self) -> Element<'_, Message> {
        let (Some(engine), Some(timer)) = (&self.engine, self.focused_timer()) else {
            return Space::new().into();
        };
        let picker = container(
            button(row![
                text(timer_label(timer))
                    .size(TEXT_TITLE)
                    .width(Length::Fill),
                text(if self.mini_picker_open { "▴" } else { "▾" }).size(TEXT_TITLE),
            ])
            .padding([SPACE_M, SPACE_L])
            .width(Length::Fill)
            .style(button::secondary)
            .on_press(Message::ToggleMiniTimerPicker),
        )
        .id(Id::new("mini-timer-picker"));
        if self.mini_picker_open {
            let choices = column(engine.timers().iter().map(|choice| {
                container(
                    button(
                        text(timer_label(choice))
                            .size(TEXT_TITLE)
                            .width(Length::Fill),
                    )
                    .on_press(Message::FocusTimer(choice.id.clone()))
                    .padding([SPACE_M, SPACE_L])
                    .width(Length::Fill)
                    .style(if choice.id == timer.id {
                        button::primary
                    } else {
                        button::secondary
                    }),
                )
                .id(format!("mini-choice-{}", choice.id))
                .into()
            }))
            .spacing(SPACE_XS);
            return column![picker, choices].spacing(SPACE_M).into();
        }
        let total = timer.total_ms();
        let running = engine.running_timers().count();
        let show_running_count = running > usize::from(timer.state == TimerState::Running);
        let (label, action) = self.clock_action(timer);

        column![
            picker,
            text(format_duration(total))
                .font(Font::MONOSPACE)
                .size(TEXT_CLOCK)
                .width(Length::Fill)
                .height(Length::Fixed(CLOCK_HEIGHT))
                .center(),
            row![
                text(format_decimal_hours(total)).size(TEXT_TITLE),
                Space::new().width(Length::Fill),
                show_running_count.then(|| text(format!("{running} running")).size(TEXT_DEFAULT)),
            ]
            .align_y(iced::Alignment::Center),
            self.mini_guidance(),
            container(
                button(text(label).size(TEXT_TITLE).width(Length::Fill).center())
                    .on_press_maybe(action)
                    .width(Length::Fill)
                    .height(Length::Fixed(BUTTON_HEIGHT)),
            )
            .id(Id::new("mini-primary-action")),
        ]
        .spacing(SPACE_M)
        .width(Length::Fill)
        .into()
    }

    fn mini_guidance(&self) -> Element<'_, Message> {
        let message = if self.sync_error.is_some() {
            if self.pending_sync_start.is_some() {
                Some("Timer hasn’t started. Open Full view to retry sync and start it.".to_owned())
            } else {
                Some(
                    "Sync failed. Open Full view to retry sync. Your local history is saved."
                        .to_owned(),
                )
            }
        } else if self.sync_enabled() {
            if self.sync_busy {
                Some(if self.pending_sync_start.is_some() {
                    "Checking access before starting this timer.".to_owned()
                } else {
                    "Syncing timer changes. Start is available when sync finishes.".to_owned()
                })
            } else if self.remote_handoff_available()
                && !self.local_session_matches_remote_handoff()
            {
                if self.can_accept_remote_handoff() {
                    Some("A paused session is ready. Open Full view to continue here.".to_owned())
                } else {
                    Some("Another local session is saved. Open Full view to review it.".to_owned())
                }
            } else if self.remote_owner_active() {
                if self.handoff_request_busy
                    || self.handoff_request.as_ref().is_some_and(|request| {
                        request.status == lbx_timer::sync::SyncHandoffRequestStatus::Pending
                    })
                {
                    Some(
                        "Waiting for the other computer to pause. Open Full view to check."
                            .to_owned(),
                    )
                } else if self.can_accept_remote_handoff() {
                    Some(
                        "A timer is running elsewhere. Open Full view to ask it to pause."
                            .to_owned(),
                    )
                } else {
                    Some("Another local session is saved. Open Full view to review it.".to_owned())
                }
            } else if self.sync_workspace.is_none() {
                Some("Checking sync. Open Full view for details.".to_owned())
            } else {
                None
            }
        } else {
            self.start_guidance()
                .filter(|(_, action)| action.is_none())
                .map(|(message, _)| message)
        };
        message.map_or_else(
            || Space::new().height(Length::Fixed(0.0)).into(),
            |message| {
                container(
                    text(message)
                        .size(TEXT_SMALL)
                        .width(Length::Fill)
                        .wrapping(iced::widget::text::Wrapping::Word),
                )
                .id(Id::new("mini-guidance"))
                .width(Length::Fill)
                .into()
            },
        )
    }
}
