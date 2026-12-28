mod cruby;
mod repl;
mod ruby;
mod shell;
mod syntax;

use std::io::IsTerminal;

const USAGE: &str = "usage: rush [-c CODE | FILE [ARGS...]]";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut sh = ruby::Interp::new(false);
    match args.first().map(String::as_str) {
        Some("-h" | "--help") => println!("{USAGE}"),
        Some("-c") => match args.get(1) {
            Some(code) => sh.run_script(code),
            None => {
                eprintln!("{USAGE}");
                std::process::exit(2);
            }
        },
        // Plain Ruby files get real CRuby: exact semantics beat our subset.
        Some(path) if path.ends_with(".rb") => {
            use std::os::unix::process::CommandExt;
            let e = std::process::Command::new("ruby").args(&args).exec();
            eprintln!("rush: ruby: {e}");
            std::process::exit(127);
        }
        Some(path) => match std::fs::read_to_string(path) {
            Ok(text) => {
                sh.set_argv(&args[1..]);
                sh.run_script(&text);
            }
            Err(e) => {
                eprintln!("rush: {path}: {e}");
                std::process::exit(127);
            }
        },
        None if std::io::stdin().is_terminal() => {
            sh.shell.interactive = true;
            let level = std::env::var("SHLVL").ok().and_then(|l| l.parse::<u32>().ok()).unwrap_or(0);
            // SAFETY: single-threaded here.
            unsafe { std::env::set_var("SHLVL", level.saturating_add(1).to_string()) };
            load_config(&mut sh);
            repl::run(&mut sh);
        }
        None => {
            let text = std::io::read_to_string(std::io::stdin()).unwrap_or_default();
            sh.run_script(&text);
        }
    }
    std::process::exit(sh.shell.exit.unwrap_or(sh.shell.status));
}

fn load_config(sh: &mut ruby::Interp) {
    let base = std::env::var("XDG_CONFIG_HOME").unwrap_or_else(|_| format!("{}/.config", std::env::var("HOME").unwrap_or_default()));
    if let Ok(text) = std::fs::read_to_string(format!("{base}/rush/config.rsh")) {
        let interactive = std::mem::replace(&mut sh.shell.interactive, false);
        sh.run_script(&text);
        sh.shell.interactive = interactive;
    }
}
