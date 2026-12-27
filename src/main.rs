#![cfg_attr(not(test), windows_subsystem = "windows")]

mod app;
mod scan;
mod tree;
mod treemap;
mod win;

use std::process::ExitCode;
use tree::{human, thousands};

const HELP: &str = "\
Usage:
  driverviewer                     open the window
  driverviewer --drive C:          open the window and scan a drive or folder
  driverviewer --scan PATH         scan and print a summary
      --top N                      how many files and folders to list (default 10)
      --csv FILE                   also save everything as CSV
      --walk                       do not use the fast MFT scan";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let value = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1));

    if args.iter().any(|a| a == "--help" || a == "-h") {
        win::attach_console();
        println!("{HELP}");
        return ExitCode::SUCCESS;
    }
    if args.iter().any(|a| a == "--scan") {
        win::attach_console();
        let top = value("--top").and_then(|v| v.parse().ok()).unwrap_or(10);
        let walk = args.iter().any(|a| a == "--walk");
        let Some(path) = value("--scan") else {
            eprintln!("{HELP}");
            return ExitCode::FAILURE;
        };
        return match report(path, top, walk, value("--csv")) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("Error: {e}");
                ExitCode::FAILURE
            }
        };
    }
    match app::run(value("--drive").cloned()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            rfd::MessageDialog::new()
                .set_title("DriverViewer")
                .set_level(rfd::MessageLevel::Error)
                .set_description(format!("Could not open the window: {e}"))
                .show();
            ExitCode::FAILURE
        }
    }
}

fn report(path: &str, top: usize, walk: bool, csv: Option<&String>) -> std::io::Result<()> {
    let s = scan::scan(path, walk, &scan::Progress::default())?;
    let t = &s.tree;
    let r = t.node(t.root);
    if let Some(note) = &s.note {
        println!("{note}");
    }
    println!(
        "{}: {} files, {} folders, {} on disk ({} bytes), {} logical ({} bytes)",
        t.root_path,
        thousands(r.files as u64),
        thousands(r.dirs as u64),
        human(r.alloc),
        r.alloc,
        human(r.size),
        r.size
    );
    println!("{} in {:.2} s, {} skipped", s.method, s.elapsed.as_secs_f64(), s.skipped);
    println!("\nLargest in {}:", t.root_path);
    for i in t.children(t.root).take(top) {
        println!("{:>10}  {}", human(t.node(i).alloc), t.name(i));
    }
    println!("\nLargest files:");
    for i in t.files_by_size().into_iter().take(top) {
        println!("{:>10}  {}", human(t.node(i).alloc), t.path(i));
    }
    if let Some(csv) = csv {
        t.write_csv(std::fs::File::create(csv)?)?;
        println!("\nSaved {csv}");
    }
    Ok(())
}
