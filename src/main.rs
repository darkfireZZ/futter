// TODO: Add documentation
//#![doc = include_str!("../README.md")]
#![deny(unsafe_code)]
#![warn(
    clippy::all,
    clippy::pedantic,
    clippy::absolute_paths,
    clippy::allow_attributes_without_reason,
    clippy::cargo,
    clippy::dbg_macro,
    clippy::exit,
    clippy::todo,
    clippy::unimplemented,
    clippy::unwrap_used,
    missing_debug_implementations,
    missing_docs
)]
#![allow(clippy::too_many_lines, reason = "I occasionally like long functions")]

use {
    anyhow::{Context, anyhow, bail},
    clap::{Parser, Subcommand},
    std::{
        collections::HashSet,
        env,
        fs::{self, File},
        io::{self, BufRead, BufReader, BufWriter, Write},
        path::PathBuf,
        process::{self, Stdio},
        str::FromStr,
    },
};

/// Print an error message to stderr
macro_rules! error {
    ($($arg:tt)*) => {
        eprintln!("ERROR: {}", format!($($arg)*));
    };
}

// ================= Main Functions ================= //

fn main() {
    if let Err(error) = run() {
        error!("{error:?}");
        process::exit(1);
    }
}

fn run() -> anyhow::Result<()> {
    let args = Cli::parse();
    let config = Config::read().context("Failed to read config file")?;
    let persistence_dir = persistence_dir()?;
    fs::create_dir_all(&persistence_dir)
        .with_context(|| format!("Failed to create directory {}", persistence_dir.display()))?;
    match args.command {
        Command::List {
            feed,
            show_feed,
            show_index,
        } => {
            let unread_entries = read_unread_entries()?;
            for (index, entry) in unread_entries.iter().enumerate() {
                if let Some(feed) = &feed {
                    if entry.feed != *feed {
                        continue;
                    }
                }
                if show_index {
                    print!("{index} ");
                }
                if show_feed {
                    print!("{} ", entry.feed);
                }
                println!("{}", entry.url);
            }
        }
        Command::ListFeeds => {
            for feed in &config.feeds {
                println!("{}", feed.name);
            }
        }
        Command::Open { entry, remove } => {
            let mut unread_entries = read_unread_entries()?;
            let index = entry.get_index(&unread_entries)?;
            let url = &unread_entries[index].url;
            config.open_url(url)?;
            if remove {
                unread_entries.remove(index);
                write_unread_entries(&unread_entries)?;
            }
        }
        Command::Remove { entry } => {
            let mut unread_entries = read_unread_entries()?;
            let index = entry.get_index(&unread_entries)?;
            unread_entries.remove(index);
            write_unread_entries(&unread_entries)?;
        }
        Command::Update => {
            let mut seen_entries = read_seen_entries()?;
            let mut unread_entries = read_unread_entries()?;
            // Prepend the futter scripts directory to the PATH environment variable
            let mut path = scripts_dir()?.into_os_string();
            if let Some(old_path) = env::var_os("PATH") {
                path.push(":");
                path.push(&old_path);
            }
            let mut count = 0;
            for feed in &config.feeds {
                let output = match process::Command::new("sh")
                    .arg("-c")
                    .arg(&feed.shell_command)
                    .env("PATH", &path)
                    .stdout(Stdio::piped())
                    .spawn()
                    .and_then(process::Child::wait_with_output)
                {
                    Ok(output) => output,
                    Err(error) => {
                        error!("Failed to update feed {}: {error}", feed.name);
                        continue;
                    }
                };

                if !output.status.success() {
                    error!("Failed to update feed {}", feed.name);
                    continue;
                }

                for url in output.stdout.lines() {
                    // This could raise an error if the output is not valid UTF-8
                    let url = match url {
                        Ok(url) => url,
                        Err(error) => {
                            error!("Failed to read line from feed {}: {error}", feed.name);
                            continue;
                        }
                    };
                    if seen_entries.contains(&url) {
                        continue;
                    }
                    count += 1;
                    seen_entries.insert(url.clone());
                    unread_entries.push(UnreadEntry {
                        feed: feed.name.clone(),
                        url,
                    });
                }
            }
            // We first want to write the unread entries.
            // If we were to first write the seen entries and then fail to write the unread
            // entries, the user would never be able to see the new entries.
            write_unread_entries(&unread_entries)?;
            write_seen_entries(&seen_entries)?;
            println!("Added {count} new entries");
        }
    }
    Ok(())
}

// ================= Command Line Interface Definition ================= //

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List all unread entries
    #[clap(name = "ls")]
    List {
        /// The feed to list entries from
        feed: Option<String>,
        /// Show the feed name for each entry
        #[clap(short = 'f', long = "feed")]
        show_feed: bool,
        /// Show the index of the entry
        #[clap(short = 'i', long = "index")]
        show_index: bool,
    },
    /// List all feeds
    #[clap(name = "ls-feeds")]
    ListFeeds,
    /// Open an entry in the browser
    ///
    /// The entry can be specified by its index.
    /// Alternatively, a feed can be specified to open the oldest unread entry from that feed.
    /// If no entry is specified, the oldest unread entry is opened.
    Open {
        /// The entry to open
        #[arg(default_value = "0")]
        entry: OpenEntry,
        /// Remove the entry after opening it
        #[clap(short, long)]
        remove: bool,
    },
    /// Mark an entry as read
    ///
    /// If no entry is specified, the most recently opened entry is marked as read.
    #[clap(name = "rm")]
    Remove {
        /// The entry to mark as read
        #[arg(default_value = "0")]
        entry: OpenEntry,
    },
    /// Update all feeds
    Update,
}

#[derive(Clone, Debug)]
enum OpenEntry {
    Feed(String),
    Index(usize),
}

impl OpenEntry {
    fn get_index(&self, unread_entries: &[UnreadEntry]) -> anyhow::Result<usize> {
        match self {
            OpenEntry::Feed(feed) => unread_entries
                .iter()
                .enumerate()
                .find_map(|(index, entry)| {
                    if &entry.feed == feed {
                        Some(index)
                    } else {
                        None
                    }
                })
                .ok_or_else(|| anyhow!("No unread entries in feed {}", feed)),
            OpenEntry::Index(index) => {
                if *index >= unread_entries.len() {
                    Err(if *index == 0 {
                        anyhow!("No unread entries")
                    } else {
                        anyhow!("Invalid index: {index}")
                    })
                } else {
                    Ok(*index)
                }
            }
        }
    }
}

impl FromStr for OpenEntry {
    type Err = anyhow::Error;

    fn from_str(entry: &str) -> Result<Self, Self::Err> {
        if let Ok(index) = entry.parse() {
            Ok(Self::Index(index))
        } else if is_valid_feed_name(entry) {
            Ok(Self::Feed(entry.to_string()))
        } else {
            bail!("Invalid entry: {entry}")
        }
    }
}

// ================= Directory "Constants" ================= //

fn home_dir() -> anyhow::Result<PathBuf> {
    env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("Failed to read $HOME environment variable"))
}

fn config_dir() -> anyhow::Result<PathBuf> {
    home_dir().map(|home| home.join(".config/futter"))
}

fn scripts_dir() -> anyhow::Result<PathBuf> {
    config_dir().map(|dir| dir.join("scripts"))
}

fn seen_path() -> anyhow::Result<PathBuf> {
    persistence_dir().map(|dir| dir.join("seen"))
}

fn unread_path() -> anyhow::Result<PathBuf> {
    persistence_dir().map(|dir| dir.join("unread"))
}

fn persistence_dir() -> anyhow::Result<PathBuf> {
    home_dir().map(|home| home.join(".futter"))
}

// ================= File I/O Functions ================= //

fn read_seen_entries() -> anyhow::Result<HashSet<String>> {
    let seen_entries_path = seen_path()?;
    let seen_entries_file = match File::open(&seen_entries_path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(HashSet::new());
        }
        Err(err) => {
            return Err(err).context(format!(
                "Failed to open file {}",
                seen_entries_path.display()
            ));
        }
    };
    BufReader::new(seen_entries_file)
        .lines()
        .collect::<Result<HashSet<_>, _>>()
        .with_context(|| format!("Failed to read file {}", seen_entries_path.display()))
}

fn write_seen_entries(seen_entries: &HashSet<String>) -> anyhow::Result<()> {
    let seen_entries_path = seen_path()?;
    let seen_entries_file = File::create(&seen_entries_path).with_context(|| {
        format!(
            "Failed to open or create file {}",
            seen_entries_path.display()
        )
    })?;
    let mut writer = BufWriter::new(seen_entries_file);
    for entry in seen_entries {
        writeln!(writer, "{entry}")
            .with_context(|| format!("Failed to write to file {}", seen_entries_path.display()))?;
    }
    Ok(())
}

#[derive(Debug)]
struct UnreadEntry {
    feed: String,
    url: String,
}

fn read_unread_entries() -> anyhow::Result<Vec<UnreadEntry>> {
    let unread_entries_path = unread_path()?;
    let unread_entries_file = match File::open(&unread_entries_path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(Vec::new());
        }
        Err(err) => {
            return Err(err).context(format!(
                "Failed to open file {}",
                unread_entries_path.display()
            ));
        }
    };
    BufReader::new(unread_entries_file)
        .lines()
        .map(|line| {
            let line = line.with_context(|| {
                format!("Failed to read file {}", unread_entries_path.display())
            })?;
            let (feed, url) = line
                .split_once(' ')
                .ok_or_else(|| anyhow!("Unread entries file is malformed"))?;
            Ok(UnreadEntry {
                feed: feed.to_string(),
                url: url.trim_ascii_start().to_string(),
            })
        })
        .collect()
}

fn write_unread_entries(unread_entries: &[UnreadEntry]) -> anyhow::Result<()> {
    let unread_path = unread_path()?;
    let unread_entries_file = File::create(&unread_path)
        .with_context(|| format!("Failed to open or create file {}", unread_path.display()))?;
    let mut writer = BufWriter::new(unread_entries_file);
    for entry in unread_entries {
        writeln!(writer, "{} {}", entry.feed, entry.url)
            .with_context(|| format!("Failed to write to file {}", unread_path.display()))?;
    }
    Ok(())
}

// ================= Config File ================= //

#[derive(Debug)]
struct Config {
    feeds: Vec<Feed>,
    open_with_command: Option<String>,
}

impl Config {
    fn open_url(&self, url: &str) -> anyhow::Result<()> {
        let status = match &self.open_with_command {
            Some(command) => process::Command::new("sh")
                .arg("-c")
                .arg(format!("{command} {url}"))
                .status(),
            None => process::Command::new("xdg-open").arg(url).status(),
        };
        let status = status.with_context(|| format!("Failed to open URL {url}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(anyhow!(
                "Failed to open URL {url}: Process exited with status {status}"
            ))
        }
    }

    fn read() -> anyhow::Result<Self> {
        let config_dir = config_dir()?;
        let config_file_path = config_dir.join("config");
        let config_file = File::open(&config_file_path).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                anyhow!(
                    "Config file not found, please create a config file at {}",
                    config_file_path.display()
                )
            } else {
                anyhow::Error::from(error).context(format!(
                    "Failed to open config file at {}",
                    config_file_path.display()
                ))
            }
        })?;
        let reader = BufReader::new(config_file);
        let mut feeds = Vec::new();
        let mut open_with_command = None;
        for (line_number, line) in reader.lines().enumerate().map(|(i, l)| (i + 1, l)) {
            let line = line?;
            // Remove comments and trim whitespace
            let line = line
                .split_once('#')
                .map_or(line.as_str(), |(line, _)| line)
                .trim();
            if line.is_empty() {
                continue;
            }
            let (command, args) = line
                .split_once(' ')
                .ok_or_else(|| anyhow!("Invalid line: {line_number}"))?;
            let args = args.trim_ascii_start();
            match command {
                "feed" => {
                    let (name, shell_command) = args
                        .split_once(' ')
                        .ok_or_else(|| anyhow!("Invalid feed definition ({line_number})"))?;
                    if !is_valid_feed_name(name) {
                        bail!("Invalid feed name ({line_number}): {name}");
                    }
                    feeds.push(Feed {
                        name: name.to_string(),
                        shell_command: shell_command.to_string(),
                    });
                }
                "open-with" => {
                    if open_with_command.is_some() {
                        bail!("Duplicate open-with command ({line_number})");
                    }
                    open_with_command = Some(args.to_string());
                }
                _ => bail!("Invalid command ({line_number}): {command}"),
            }
        }
        Ok(Self {
            feeds,
            open_with_command,
        })
    }
}

// ================= Feed Struct ================= //

#[derive(Debug)]
struct Feed {
    name: String,
    shell_command: String,
}

fn is_valid_feed_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}
