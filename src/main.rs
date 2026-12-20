mod app;
mod widgets;

fn main() -> iced::Result {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    if let Some(code) = lbx_timer::sync_client::handle_cli(&args) {
        std::process::exit(code);
    }
    app::run()
}
