use chrono::Utc;
use lbx_timer::{AppData, TimerEngine};
use std::error::Error;
use std::path::PathBuf;

fn main() -> Result<(), Box<dyn Error>> {
    let database = std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .ok_or("pass a new disposable database path")?;
    if database.exists() {
        return Err("refusing to overwrite an existing database".into());
    }

    let data = AppData::open(database)?;
    let mut engine = TimerEngine::boot_synced(data, Utc::now(), 0)?;
    let handoff = engine.pause_for_handoff(Utc::now(), 0)?;
    if !handoff.is_pristine_placeholder() {
        return Err("fixture did not produce a pristine placeholder".into());
    }
    println!("Disposable legacy placeholder checkpoint created.");
    Ok(())
}
