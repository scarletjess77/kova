//! Kova engine: everything with side effects. Storage, downloads, running cores,
//! talking to them, and the system proxy. The UI layer (Tauri) only calls [`Engine`].

pub mod backup;
pub mod cores;
pub mod diag;
pub mod engine;
pub mod fetch;
pub mod geodata;
pub mod icons;
pub mod mihomo_api;
pub mod node_details;
mod node_diagnosis;
pub mod process;
pub mod programs;
pub mod quality;
pub mod secret;
pub mod service;
pub mod sitecheck;
pub mod smart;
pub mod store;
pub mod sysproxy;
mod tls_probe;
#[cfg(target_os = "linux")]
pub mod tun_linux;
pub mod tun_rights;
pub mod udp_probe;

pub use engine::lookup::{CountedRule, Naming, RouteAnswer, RuleHits, Taken, Way};
pub use engine::{Engine, Event, NodeView, Status, TrafficExhaustionEstimate, TrafficHistoryDay, TrafficHistoryProgram, TrafficHistoryReport};
pub use node_details::NodeDetails;
pub use node_diagnosis::{DiagnosisStatus, NodeDiagnosis, NodeSpeed};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("{}", net_message(.0))]
    Net(reqwest::Error),
    #[error("{0}")]
    Http(String),
    #[error("{0}")]
    Core(String),
    #[error("the config is invalid: {0}")]
    Config(String),
    #[error("{0}")]
    Parse(#[from] kova_core::subscription::ParseError),
    #[error("{0}")]
    Other(String),
    /// A download was refused: its address, or where a name leads, is this computer's own.
    #[error("{0}")]
    Refused(String),
}

/// A subscription's address is its access key, and reqwest names the address in its
/// errors; they reach the window, the log file and reports, so it is taken out here.
impl From<reqwest::Error> for Error {
    fn from(e: reqwest::Error) -> Self {
        Error::Net(e.without_url())
    }
}

fn net_message(e: &reqwest::Error) -> String {
    // The TLS reasons sit deep in the error's causes, and a failed handshake also counts
    // as "could not connect", which would hide them.
    let chain = fetch::describe(e).to_ascii_lowercase();
    if chain.contains("protocolversion") || chain.contains("peer is incompatible") || chain.contains("unsupported protocol version") {
        return "the server uses an outdated encryption (TLS 1.0 or 1.1) that Kova doesn't accept. Ask the provider to update the server".into();
    }
    if chain.contains("invalid peer certificate") {
        return "the server's certificate isn't trusted (expired, self-signed or for another name)".into();
    }
    if e.is_timeout() {
        "the server took too long to answer".into()
    } else if e.is_connect() {
        "could not connect to the server. Check the address and your connection".into()
    } else if e.is_decode() {
        "the server sent something that is not a subscription".into()
    } else {
        format!("network error: {e}")
    }
}

impl serde::Serialize for Error {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_string())
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;
