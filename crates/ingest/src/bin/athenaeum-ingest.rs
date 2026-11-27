//! athenaeum-ingest - CLI for bulk ingestion of PDF, EPUB, Markdown, and Word (.docx) files
//! into the personal library, plus `list`, `delete`, and guarded `--prune` library management.

use anyhow::{Context, Result};
use athenaeum_core::{Config, Engine, OllamaEmbedder};
use athenaeum_ingest::{
    delete_document, discover_documents, ingest, list_documents, prune_missing, IngestError,
    PruneOutcome,
};
use clap::{Parser, Subcommand};
use std::path::{Path, PathBuf};

/// Command-line interface: `athenaeum-ingest <DIR> [-r] [-v] [--prune]` or a subcommand.
#[derive(Parser, Debug)]
#[command(name = "athenaeum-ingest")]
#[command(
    about = "Ingest PDF, EPUB, Markdown, and Word (.docx) files into the personal library, and list or delete stored documents",
    long_about = None
)]
#[command(args_conflicts_with_subcommands = true)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    /// Directory containing PDF, EPUB, Markdown, or Word (.docx) files to ingest
    #[arg(value_name = "DIR")]
    directory: Option<PathBuf>,

    /// Recursively ingest files in subdirectories
    #[arg(short, long)]
    recursive: bool,

    /// Verbose output
    #[arg(short, long)]
    verbose: bool,

    /// After ingesting, remove stored documents under DIR whose files no longer exist
    #[arg(long)]
    prune: bool,

    /// Allow --prune to remove more than half of the stored documents under DIR
    #[arg(long, requires = "prune")]
    force_prune: bool,
}

/// Library-management subcommands.
#[derive(Subcommand, Debug)]
enum Command {
    /// List documents stored in the library index
    List {
        /// Print the document list as JSON
        #[arg(long)]
        json: bool,
    },
    /// Delete a document's passages from the library index (the file is not touched)
    Delete {
        /// Path of the document as ingested (the file may already be gone)
        #[arg(value_name = "PATH")]
        path: PathBuf,
    },
}

#[cfg(not(tarpaulin_include))]
#[tokio::main]
async fn main() -> Result<()> {
    let args = Cli::parse();

    if let Some(command) = args.command {
        return run_command(command).await;
    }

    let Some(directory) = args.directory else {
        anyhow::bail!("Missing DIR or subcommand; run 'athenaeum-ingest --help' for usage");
    };

    // Validate directory exists
    if !directory.is_dir() {
        anyhow::bail!("Directory does not exist: {}", directory.display());
    }

    // Initialize the engine
    let engine = open_engine().await?;

    // Collect files to ingest
    let files =
        discover_documents(&directory, args.recursive).context("Failed to discover documents")?;

    if files.is_empty() {
        println!(
            "No PDF, EPUB, Markdown, or Word (.docx) files found in {}",
            directory.display()
        );
        if args.prune {
            run_prune(&engine, &directory, args.recursive, args.force_prune).await?;
        }
        return Ok(());
    }

    println!(
        "Found {} file(s) to ingest in {}",
        files.len(),
        directory.display()
    );

    // Ingest files
    let mut total_documents = 0;
    let mut total_chunks = 0;
    let mut failed_files = Vec::new();

    for (idx, file_path) in files.iter().enumerate() {
        let file_name = file_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown");

        print!("[{}/{}] Ingesting {}... ", idx + 1, files.len(), file_name);
        std::io::Write::flush(&mut std::io::stdout()).ok();

        match ingest(&engine, file_path).await {
            Ok(summary) => {
                println!("✓ ({} chunks)", summary.chunks);
                total_documents += summary.documents;
                total_chunks += summary.chunks;

                if args.verbose {
                    println!("  Path: {}", file_path.display());
                }
            }
            Err(e) => {
                println!("✗ Error: {}", e);
                failed_files.push((file_name.to_string(), e.to_string()));
            }
        }
    }

    // Print summary
    println!("\n{}", "=".repeat(60));
    println!("Ingestion Summary");
    println!("{}", "=".repeat(60));
    println!("Total files processed: {}", files.len());
    println!("Successful: {}", files.len() - failed_files.len());
    println!("Failed: {}", failed_files.len());
    println!("Total documents: {}", total_documents);
    println!("Total chunks: {}", total_chunks);

    if !failed_files.is_empty() {
        println!("\nFailed Files:");
        for (file_name, error) in failed_files {
            println!("  - {}: {}", file_name, error);
        }
    }

    if args.prune {
        run_prune(&engine, &directory, args.recursive, args.force_prune).await?;
    }

    Ok(())
}

/// Open the production engine (Ollama embedder + default LanceDB path).
#[cfg(not(tarpaulin_include))]
async fn open_engine() -> Result<Engine<OllamaEmbedder>> {
    Engine::new(Config::default())
        .await
        .context("Failed to initialize search engine")
}

/// Remove stored documents under `directory` whose files no longer exist.
///
/// Safety-stop skips are reported and are not errors (exit code 0).
#[cfg(not(tarpaulin_include))]
async fn run_prune(
    engine: &Engine<OllamaEmbedder>,
    directory: &Path,
    recursive: bool,
    force: bool,
) -> Result<()> {
    let outcome = prune_missing(engine, directory, recursive, force)
        .await
        .context("Failed to prune missing documents")?;
    let shown = directory.display();
    match outcome {
        PruneOutcome::Pruned(removed) => {
            let count = removed.len();
            println!("Pruned {count} document(s) whose files no longer exist");
            for doc_id in &removed {
                println!("  - {doc_id}");
            }
        }
        PruneOutcome::SkippedEmptyDir => println!(
            "Prune skipped: no supported files found under {shown} (empty or unmounted directory?)"
        ),
        PruneOutcome::SkippedOverCap {
            would_remove,
            in_scope,
        } => println!(
            "Prune skipped: {would_remove} of {in_scope} stored document(s) under {shown} are missing (more than half); re-run with --prune --force-prune to remove them"
        ),
    }
    Ok(())
}

/// Execute a library-management subcommand.
#[cfg(not(tarpaulin_include))]
async fn run_command(command: Command) -> Result<()> {
    let engine = open_engine().await?;
    match command {
        Command::List { json } => {
            let docs = list_documents(&engine)
                .await
                .context("Failed to list documents")?;
            if json {
                let rendered = serde_json::to_string_pretty(&docs)?;
                println!("{rendered}");
            } else if docs.is_empty() {
                println!("The library is empty.");
            } else {
                println!("{:>6}  DOC_ID", "CHUNKS");
                for doc in &docs {
                    println!("{:>6}  {}", doc.chunks, doc.doc_id);
                }
                let count = docs.len();
                println!("\n{count} document(s)");
            }
            Ok(())
        }
        Command::Delete { path } => match delete_document(&engine, &path).await {
            Ok(summary) => {
                println!(
                    "Deleted {} chunk(s) for {}",
                    summary.deleted_chunks, summary.doc_id
                );
                Ok(())
            }
            Err(IngestError::NotFound(doc_id)) => anyhow::bail!(
                "No document stored for {doc_id}; run 'athenaeum-ingest list' to see stored document ids"
            ),
            Err(e) => Err(e).context("Failed to delete document"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn legacy_dir_form_parses() {
        let cli = Cli::try_parse_from(["athenaeum-ingest", "/corpus", "-r", "-v"]).unwrap();
        assert!(cli.command.is_none());
        assert_eq!(cli.directory, Some(PathBuf::from("/corpus")));
        assert!(cli.recursive);
        assert!(cli.verbose);
        assert!(!cli.prune);
        assert!(!cli.force_prune);
    }

    #[test]
    fn long_flags_with_prune_parse() {
        let argv = [
            "athenaeum-ingest",
            "/corpus",
            "--recursive",
            "--verbose",
            "--prune",
        ];
        let cli = Cli::try_parse_from(argv).unwrap();
        assert!(cli.command.is_none());
        assert_eq!(cli.directory, Some(PathBuf::from("/corpus")));
        assert!(cli.recursive);
        assert!(cli.verbose);
        assert!(cli.prune);
    }

    #[test]
    fn force_prune_requires_prune() {
        let without = ["athenaeum-ingest", "/corpus", "--force-prune"];
        assert!(Cli::try_parse_from(without).is_err());

        let with = ["athenaeum-ingest", "/corpus", "--prune", "--force-prune"];
        let cli = Cli::try_parse_from(with).unwrap();
        assert!(cli.prune);
        assert!(cli.force_prune);
    }

    #[test]
    fn list_subcommand_parses() {
        let cli = Cli::try_parse_from(["athenaeum-ingest", "list"]).unwrap();
        assert!(matches!(cli.command, Some(Command::List { json: false })));
        assert!(cli.directory.is_none());
    }

    #[test]
    fn list_json_subcommand_parses() {
        let cli = Cli::try_parse_from(["athenaeum-ingest", "list", "--json"]).unwrap();
        assert!(matches!(cli.command, Some(Command::List { json: true })));
    }

    #[test]
    fn delete_subcommand_parses() {
        let cli = Cli::try_parse_from(["athenaeum-ingest", "delete", "/corpus/a.md"]).unwrap();
        match cli.command {
            Some(Command::Delete { path }) => assert_eq!(path, PathBuf::from("/corpus/a.md")),
            other => panic!("expected delete subcommand, got {other:?}"),
        }
    }

    #[test]
    fn no_arguments_parse_to_empty_cli() {
        let cli = Cli::try_parse_from(["athenaeum-ingest"]).unwrap();
        assert!(cli.command.is_none());
        assert!(cli.directory.is_none());
    }

    #[test]
    fn delete_requires_a_path() {
        assert!(Cli::try_parse_from(["athenaeum-ingest", "delete"]).is_err());
    }
}
