use clap::{Parser, Subcommand};

/// Program for a document database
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
    /// Create a model, optionally with a validation schema (JSON object)
    CreateModel {
        name: String,
        schema: Option<String>,
    },
    /// Drop a model and all its documents
    DropModel { name: String },
    /// List the models with their schemas
    Models,
    /// Insert a JSON object into a model and print its generated _id
    Insert { model: String, json: String },
    /// Replace the document with the given _id by a new JSON object
    Replace {
        model: String,
        id: String,
        json: String,
    },
    /// Print the document with the given _id
    Find { model: String, id: String },
    /// Remove the document with the given _id
    Delete { model: String, id: String },
    /// Print every document of a model in _id order
    Scan { model: String },
    /// Check the catalog and every model tree, and the page accounting
    Verify,
    /// Write every logged operation to the database file and empty the WAL
    Checkpoint,
    /// Print the buffer pool counters
    Stats,
    /// Quit the REPL
    Exit,
}
