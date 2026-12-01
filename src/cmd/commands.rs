use clap::{Parser, Subcommand};

/// Program for a key - value database
#[derive(Parser, Debug)]
#[command(
    no_binary_name = true,
    name = "storage-engine",
    about,
    long_about = None,
    disable_version_flag = true
)]
pub struct Cmd {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Print the value stored under a key
    Get { key: String },
    /// Store a value under a key
    Set { key: String, value: String },
    /// Insert a JSON object as a new document and print its generated _id
    Insert { json: String },
    /// Print the document with the given _id
    Find { id: String },
    /// Remove a key
    Delete { key: String },
    /// Print every key and value in key order
    Scan,
    /// Check the B+Tree invariants and page accounting of the database file
    Verify,
    /// Write every logged operation to the database file and empty the WAL
    Checkpoint,
    /// Print the buffer pool counters
    Stats,
    /// Quit the REPL
    Exit,
}
