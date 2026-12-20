//! The clock card: the focused timer's time, state, and main actions.

use crate::app::format::*;
use crate::app::metrics::*;
use crate::app::{App, Message};
use iced::widget::{button, column, container, row, text, Id, Space};
use iced::{Element, Font, Length};
use lbx_timer::TimerState;

impl App {
    pub(super) fn clock_action(&self, timer: &lbx_timer::Timer) -> (&'static str, Option<Message>) {
        match timer.state {
            TimerState::Running => ("Pause", Some(Message::Pause(Some(timer.id.clone())))),
            TimerState::Paused => (
                "Resume",
                self.can_start_timer()
                    .then(|| Message::Start(timer.id.clone())),
            ),
            TimerState::Unstarted => (
                "Start",
                self.can_start_timer()
                    .then(|| Message::Start(timer.id.clone())),
            ),
        }
    }

    /// The large clock for the focused timer, with its primary action and
    /// End session. Every state uses the same slots so nothing moves.
    pub(crate) fn active_panel(&self) -> Element<'_, Message> {
        let can_start = self.can_start_timer();
        let focused = self.focused_timer();
        let (state, total_ms, title, action) = match focused {
            Some(timer) => {
                let (label, message) = self.clock_action(timer);
                let action = button(label).on_press_maybe(message);
                let state = if self.remote_handoff_available()
                    && !self.local_session_matches_remote_handoff()
                {
                    "Paused session"
                } else {
                    match timer.state {
                        TimerState::Running => "Running",
                        TimerState::Paused => "Paused",
                        TimerState::Unstarted => "Idle",
                    }
                };
                let mut state = if timer.is_continued() {
                    format!(
                        "{state} · This session {}",
                        format_duration(timer.elapsed_ms)
                    )
                } else {
                    state.to_owned()
                };
                if let Some(label) = self.verification_label(Some(&timer.id)) {
                    state = format!("{state} · {label}");
                }
                (
                    state,
                    timer.total_ms(),
                    compact_title(&timer.label()),
                    action,
                )
            }
            None => (
                "Idle".to_owned(),
                0,
                String::new(),
                button("Start").on_press_maybe(can_start.then_some(Message::Start(String::new()))),
            ),
        };

        let end = button("End session")
            .style(button::secondary)
            .on_press_maybe(self.can_end_session().then_some(Message::EndSession));
        let action = container(
            action
                .width(Length::Fill)
                .height(Length::Fixed(BUTTON_HEIGHT)),
        )
        .id(Id::new("primary-action"))
        .width(Length::Fill)
        .height(Length::Fixed(BUTTON_HEIGHT));
        let end = container(end.width(Length::Fill).height(Length::Fixed(BUTTON_HEIGHT)))
            .id(Id::new("end-session-action"))
            .width(Length::Fill)
            .height(Length::Fixed(BUTTON_HEIGHT));

        let guidance: Element<'_, Message> = if let Some((message, action)) = self.start_guidance()
        {
            let action: Element<'_, Message> = match action {
                Some((label, message)) => container(
                    button(label)
                        .style(button::secondary)
                        .on_press(message)
                        .height(Length::Fixed(GUIDANCE_BUTTON_HEIGHT)),
                )
                .id(Id::new("clock-guidance-action"))
                .into(),
                None => Space::new().into(),
            };
            container(
                row![
                    column![
                        text(state)
                            .size(TEXT_META)
                            .width(Length::Fill)
                            .wrapping(iced::widget::text::Wrapping::None),
                        text(message)
                            .size(TEXT_META)
                            .width(Length::Fill)
                            .wrapping(iced::widget::text::Wrapping::Word),
                    ]
                    .spacing(SPACE_2XS)
                    .width(Length::Fill),
                    action,
                ]
                .spacing(SPACE_S)
                .align_y(iced::Alignment::Center),
            )
            .id(Id::new("clock-guidance"))
            .width(Length::Fill)
            .height(Length::Fixed(CLOCK_STATE_HEIGHT))
            .into()
        } else {
            container(
                text(state)
                    .size(TEXT_BODY)
                    .width(Length::Fill)
                    .height(Length::Fixed(CLOCK_STATE_HEIGHT))
                    .center(),
            )
            .id(Id::new("clock-guidance"))
            .width(Length::Fill)
            .height(Length::Fixed(CLOCK_STATE_HEIGHT))
            .into()
        };

        container(
            column![
                text(format_duration(total_ms))
                    .font(Font::MONOSPACE)
                    .size(60.0)
                    .width(Length::Fill)
                    .height(Length::Fixed(ACTIVE_CLOCK_HEIGHT))
                    .center(),
                text(title)
                    .size(TEXT_TITLE)
                    .width(Length::Fill)
                    .height(Length::Fixed(CLOCK_TITLE_HEIGHT))
                    .center(),
                guidance,
                Space::new().height(Length::Fixed(SPACE_2XS)),
                row![action, end]
                    .spacing(SPACE_L)
                    .width(Length::Fill)
                    .height(Length::Fixed(BUTTON_HEIGHT)),
            ]
            .spacing(SPACE_XS)
            .width(Length::Fill)
            .height(Length::Fill),
        )
        .id(Id::new("active-panel"))
        .padding(PAD_PAGE)
        .style(container::rounded_box)
        .width(Length::Fill)
        .height(Length::Fixed(ACTIVE_PANEL_HEIGHT))
        .into()
    }
}
