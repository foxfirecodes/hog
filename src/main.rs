mod app;
mod scan;
mod ui;

use std::{
    io::{self, IsTerminal},
    path::PathBuf,
    process::ExitCode,
};

use clap::Parser;
use crossterm::{
    event::{DisableBracketedPaste, EnableBracketedPaste},
    execute,
};
use scan::Scope;

#[derive(Parser)]
#[command(version, about)]
struct Args {
    /// Directory to scan.
    #[arg(default_value = ".")]
    root: PathBuf,
    /// Which paths to count.
    #[arg(long, value_enum, default_value = "all")]
    scope: Scope,
    /// Start with apparent size instead of allocated disk space.
    #[arg(long)]
    apparent: bool,
    /// Include paths on filesystems mounted below the root.
    #[arg(long)]
    cross_filesystems: bool,
}

fn main() -> ExitCode {
    match run(Args::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("hog: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Args) -> io::Result<()> {
    let root = args.root.canonicalize().map_err(|error| {
        io::Error::new(error.kind(), format!("{}: {error}", args.root.display()))
    })?;
    if !root.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            format!("{}: scan root must be a directory", root.display()),
        ));
    }
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(io::Error::other("hog requires an interactive terminal"));
    }

    let mut app = app::App::new(root, args.scope, args.apparent, args.cross_filesystems)?;
    let result = (|| {
        let mut terminal = ratatui::try_init()?;
        execute!(terminal.backend_mut(), EnableBracketedPaste)?;
        ui::run(&mut terminal, &mut app)
    })();
    let _ = execute!(io::stdout(), DisableBracketedPaste);
    let restored = ratatui::try_restore();
    result.and(restored)
}
