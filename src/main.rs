//! The `heavy` command: reads the arguments, the env and the configuration, then hands over to the library.

use std::env;
use std::ffi::OsString;
use std::path::PathBuf;

use heavy::classify::{self, Disk};
use heavy::cli::{self, Command};
use heavy::config::{self, Loaded, Source};
use heavy::message::{say, show};
use heavy::model::{Lane, Request, ResourceName};
use heavy::place::Inherited;
use heavy::run::{self, CANNOT_QUEUE, Context};
use heavy::store::{Store, epoch_seconds};
use heavy::{journal, status, sys};

const WRONG_USAGE: i32 = 2;

fn main() {
    sys::open_standard_streams();
    sys::hear_of_ended_children();
    std::process::exit(heavy_main(env::args_os().skip(1).collect()));
}

fn heavy_main(args: Vec<OsString>) -> i32 {
    let command = match cli::parse(args) {
        Ok(command) => command,
        Err(problem) => {
            say(&format!("{problem}\n\n{}\n\nTry `heavy --help`.", cli::USAGE));
            return WRONG_USAGE;
        }
    };
    match command {
        Command::Help => {
            show(&format!("{}\n\n{}\n", cli::USAGE, cli::HELP));
            return 0;
        }
        Command::Version => {
            show(&format!("heavy {}\n", env!("CARGO_PKG_VERSION")));
            return 0;
        }
        _ => {}
    }
    let (directory, directory_source) =
        match (env::var_os("HEAVY_DIR").filter(|dir| !dir.is_empty()), env::var_os("HOME")) {
            (Some(directory), _) => (PathBuf::from(directory), Source::Env("HEAVY_DIR")),
            (None, Some(home)) => (PathBuf::from(home).join(config::DEFAULT_DIRECTORY), Source::Default),
            (None, None) => {
                say("set HEAVY_DIR or HOME: without one there is no directory to queue in");
                return CANNOT_QUEUE;
            }
        };
    if directory.is_relative() {
        say("HEAVY_DIR must be an absolute path: a job that changes its directory would queue somewhere else");
        return CANNOT_QUEUE;
    }
    let (file, unreadable) = match std::fs::read_to_string(directory.join(config::FILE_NAME)) {
        Ok(text) => (Some(text), None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (None, None),
        Err(error) => (None, Some(format!("{} cannot be read, so the defaults are used: {error}", config::FILE_NAME))),
    };
    let mut loaded = config::load(file.as_deref(), |name| env::var(name).ok(), sys::cores());
    loaded.file_is_valid &= unreadable.is_none();
    loaded.problems.extend(unreadable);
    let store = Store::new(directory.clone(), loaded.config.policy.layout);
    match command {
        Command::Config => show_config(&loaded, &directory.to_string_lossy(), directory_source),
        Command::Status => {
            show(&status::status(&store, &loaded.config));
            0
        }
        Command::Report { days } => {
            let log = match std::fs::read(store.log_path()) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    say(&format!("cannot read {}: {error}", store.log_path().display()));
                    return 1;
                }
                log => log.unwrap_or_default(),
            };
            show(&journal::report(&log, epoch_seconds() - f64::from(days) * 86400.0));
            0
        }
        Command::Run { lane, resources, argv } => {
            for problem in &loaded.problems {
                say(problem);
            }
            run_job(&store, &loaded, lane, &resources, argv)
        }
        Command::Help | Command::Version => unreachable!("handled before the directory is read"),
    }
}

fn show_config(loaded: &Loaded, directory: &str, directory_source: Source) -> i32 {
    show(&loaded.describe(directory, directory_source));
    for problem in &loaded.problems {
        say(problem);
    }
    if loaded.file_is_valid { 0 } else { WRONG_USAGE }
}

fn run_job(store: &Store, loaded: &Loaded, lane: Lane, explicit: &[ResourceName], argv: Vec<OsString>) -> i32 {
    if let Err(error) = store.prepare() {
        say(&format!("cannot queue in {}: {error}", store.directory().display()));
        return CANNOT_QUEUE;
    }
    let config = &loaded.config;
    // Read now: the job may remove its own directory.
    let directory = env::current_dir().ok();
    let directory_name = directory.as_ref().and_then(|directory| directory.file_name()).unwrap_or_default().to_owned();
    let words = classify::lossy_words(&argv);
    let program_at = classify::program_index(&words, &config.wrappers);
    let script = classify::script_text(&argv, program_at, env::var_os("PATH").as_deref(), &Disk);
    let request = Request {
        lane,
        directory_name,
        needs: classify::needs(&argv, script.as_deref(), explicit, &config.resources),
        program: words[program_at].rsplit('/').next().unwrap_or_default().to_owned(),
        argv,
    };
    let context =
        Context { config, store, files: &Disk, inherited: Inherited::from_env(), directory: directory.as_deref() };
    run::run(&context, &request)
}
