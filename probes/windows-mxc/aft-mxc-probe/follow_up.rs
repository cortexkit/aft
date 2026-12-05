#[path = "follow_up_network.rs"]
mod network;
#[path = "follow_up_powershell.rs"]
mod powershell;

use std::path::PathBuf;
use std::{env, fs};

use crate::{check, Fixture, Result};

pub(crate) fn run(f: &Fixture) -> Result<i32> {
    anyhow::ensure!(f.win32k_diagnostic, "follow-up requires Win32k allowed");
    println!("Follow-up: Win32k allowed (ui.disable = false)");
    fs::create_dir(&f.rw)?;
    fs::create_dir(&f.ro)?;
    fs::write(f.rw.join("denied.txt"), "original")?;
    let system = PathBuf::from(
        env::var_os("SystemRoot")
            .ok_or_else(|| anyhow::anyhow!("SystemRoot missing from the runner environment"))?,
    )
    .join("System32");

    let powershell_ran = check("PowerShell autoload matrix setup", || {
        powershell::matrix(f, &system)
    });
    network::observe(f, &system);
    Ok(i32::from(!powershell_ran))
}
