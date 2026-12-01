//! Lab mode: memd as a client of the Meilisearch Lab Memory API.
//!
//! With `[lab] enabled = true` the daemon runs no Meilisearch of its own; the
//! MCP tools, the CLI and the hooks read and write the team's Memory through
//! the Lab's REST API instead (see `docs/lab.mdx`).

pub mod cli;
pub mod client;
pub mod crawl;
pub mod credentials;
pub mod oauth;
pub mod scope;

pub use client::LabClient;

/// Exit non-zero with a short message for commands Lab mode does not have.
pub fn unavailable(command: &str) -> ! {
    eprintln!(
        "`memd {command}` is not available in Lab mode (it needs the local engine). Run `memd logout` to go back to local mode."
    );
    std::process::exit(2)
}
