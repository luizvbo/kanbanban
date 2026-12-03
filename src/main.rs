use anyhow::Result;
use clap::Parser;
use crossterm::{
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{Terminal, backend::CrosstermBackend};
use std::io::stdout;
use std::path::PathBuf;

// Import from the library crate
use kanbanban::Args;
use kanbanban::app::App;
use kanbanban::handler;
use kanbanban::ui;

fn main() -> Result<()> {
    // Restore the terminal before crashing so the user sees the normal panic message.
    let default_panic = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(stdout(), LeaveAlternateScreen);
        default_panic(info);
    }));
    let args = Args::parse();

    // Load the data file *before* touching the terminal so a corrupt or
    // unreadable file exits cleanly with a normal error message.
    let data_path = args.path.unwrap_or_else(|| PathBuf::from("kbb.yaml"));
    let mut app = App::new(data_path)?;

    // Any error inside the TUI loop must still restore the terminal —
    // an early `?` would otherwise leave the shell in raw mode.
    let res = run_tui(&mut app);

    disable_raw_mode()?;
    execute!(stdout(), LeaveAlternateScreen)?;

    res
}

fn run_tui(app: &mut App) -> Result<()> {
    enable_raw_mode()?;
    let mut stdout = stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    terminal.clear()?;

    let res = event_loop(&mut terminal, app);

    terminal.show_cursor()?;
    res
}

fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    app: &mut App,
) -> Result<()> {
    let mut redraw = true;
    loop {
        if redraw {
            terminal.draw(|f| {
                ui::draw(f, app);
            })?;
            redraw = false;
        }

        if handler::handle_events(app)? {
            redraw = true;
        }

        // Clear expired success messages once. Errors stay visible and need
        // no timer.
        if !app.status_is_error
            && app
                .status_time
                .is_some_and(|time| time.elapsed().as_secs() >= 3)
        {
            app.status_message = None;
            app.status_time = None;
            redraw = true;
        }

        if app.should_redraw {
            terminal.clear()?;
            app.should_redraw = false;
            redraw = true;
        }

        if app.should_quit {
            break;
        }
    }
    Ok(())
}
