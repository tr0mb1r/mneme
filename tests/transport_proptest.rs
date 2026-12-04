//! Property tests for the wire layer: the JSON-RPC parser behind
//! `McpSession::handle_frame`, and a real connection served by rmcp.
//!
//! The invariant: no input — random bytes, malformed JSON, embedded
//! NULs, stray JSON-RPC — should panic or kill a connection. Every bad
//! line is either answered or skipped, and the server keeps going.

use std::sync::Arc;
use std::time::Duration;

use mneme::mcp::jsonrpc::parse_inbound;
use mneme::mcp::resources::ResourceRegistry;
use mneme::mcp::server::Server;
use mneme::mcp::tools::ToolRegistry;
use mneme::storage::memory_impl::MemoryStorage;
use proptest::prelude::*;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// Feed `garbage` (one line per chunk) to a fresh rmcp-served
/// connection, then a valid `initialize`, and return whether the
/// `initialize` was answered.
async fn handshake_survives(garbage: &[Vec<u8>]) -> bool {
    let server = Server::new(
        Arc::new(ToolRegistry::new()),
        Arc::new(ResourceRegistry::new()),
        MemoryStorage::new(),
    );
    let (client, server_io) = tokio::io::duplex(1 << 20);
    let (server_read, server_write) = tokio::io::split(server_io);
    let task = tokio::spawn(server.run(server_read, server_write));
    let (client_read, mut client_write) = tokio::io::split(client);
    let mut lines = BufReader::new(client_read).lines();

    for chunk in garbage {
        client_write.write_all(chunk).await.unwrap();
        client_write.write_all(b"\n").await.unwrap();
    }
    let init = json!({"jsonrpc": "2.0", "id": "probe", "method": "initialize", "params": {
        "protocolVersion": "2025-06-18",
        "capabilities": {},
        "clientInfo": {"name": "proptest", "version": "0"}
    }});
    let mut line = init.to_string();
    line.push('\n');
    if client_write.write_all(line.as_bytes()).await.is_err() {
        return false;
    }

    let answered = tokio::time::timeout(Duration::from_secs(10), async {
        while let Ok(Some(line)) = lines.next_line().await {
            if serde_json::from_str::<Value>(&line)
                .is_ok_and(|v| v["id"] == "probe" && v["result"]["serverInfo"]["name"] == "mneme")
            {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    drop(client_write);
    drop(lines);
    let _ = tokio::time::timeout(Duration::from_secs(10), task).await;
    answered
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

proptest! {
    /// `parse_inbound` never panics on arbitrary bytes. Either it
    /// returns one of the three message variants, or it returns a
    /// typed `ParseError`.
    #[test]
    fn parse_inbound_never_panics(bytes in proptest::collection::vec(any::<u8>(), 0..512)) {
        let _ = parse_inbound(&bytes);
    }

    /// `parse_inbound` never panics on bytes that are valid UTF-8.
    /// (Separate strategy because the byte strategy almost never
    /// produces well-formed UTF-8 by chance.)
    #[test]
    fn parse_inbound_never_panics_on_text(s in "\\PC{0,256}") {
        let _ = parse_inbound(s.as_bytes());
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// Random byte lines before the handshake never stop the server
    /// from answering it.
    #[test]
    fn garbage_bytes_never_kill_the_connection(
        chunks in proptest::collection::vec(
            proptest::collection::vec(any::<u8>().prop_filter("no newline", |b| *b != b'\n'), 0..128),
            0..12,
        )
    ) {
        prop_assert!(runtime().block_on(handshake_survives(&chunks)));
    }

    /// Same, for lines that are text or almost-JSON-RPC, which get
    /// further into rmcp's decoder than random bytes do.
    #[test]
    fn near_json_rpc_never_kills_the_connection(
        lines in proptest::collection::vec(
            prop_oneof![
                "\\PC{0,64}".prop_map(String::into_bytes),
                Just(br#"{"jsonrpc":"2.0"}"#.to_vec()),
                Just(br#"{"jsonrpc":"2.0","id":7,"method":"tools/list"}"#.to_vec()),
                Just(br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#.to_vec()),
                Just(br#"{"jsonrpc":"2.0","id":null,"result":{}}"#.to_vec()),
                Just(br#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#.to_vec()),
                Just(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\x00\"}".to_vec()),
            ],
            0..8,
        )
    ) {
        let lines: Vec<Vec<u8>> = lines
            .into_iter()
            .map(|l| l.into_iter().filter(|b| *b != b'\n').collect())
            .collect();
        prop_assert!(runtime().block_on(handshake_survives(&lines)));
    }
}
