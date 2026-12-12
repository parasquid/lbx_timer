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
}
