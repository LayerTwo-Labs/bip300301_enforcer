//! Shielded CSV on a BIP 300 sidechain slot (feature `shielded`).
//!
//! Phase 2 of <https://github.com/rsantacroce/cusf-shield>: the enforcer keeps
//! the Shielded CSV nullifier accumulator for one sidechain slot and serves it
//! to wallets. This is a *follower* of the validator: it reads the
//! validator's chain (`Validator::chain_diff`), fetches each block from the
//! node, and drives an `scsv_node::Node` through connects and reorgs. It
//! enforces no consensus rule, so the validator's database and its block
//! handling are left untouched; proof-verified withdrawals (a CUSF rule) are
//! Phase 4.
//!
//! The accumulator starts at the network's BIP 300 activation height, which
//! every follower therefore has to agree on. State is kept in a journal
//! (`scsv_node::store`) under `<data-dir>/<chain>/shielded/`, replayed on
//! startup; the follower then catches up from the restored tip, including
//! reorgs that happened while the enforcer was down. A journal that does not
//! replay is discarded and the state rebuilt from the activation height.

use std::{net::SocketAddr, path::Path, sync::Arc, time::Duration};

use bitcoin::BlockHash;
use bitcoin_jsonrpsee::{
    client::{GetBlockClient as _, U8Witness},
    jsonrpsee::http_client::HttpClient,
};
use futures::StreamExt as _;
use jsonrpsee::{
    RpcModule,
    server::{Server, ServerHandle},
    types::ErrorObjectOwned,
};
use miette::Diagnostic;
use parking_lot::RwLock;
use scsv_node::{
    ConnectSummary, Node, NodeError,
    store::{NodeStore, StoreError},
};
use serde::Serialize;
use thiserror::Error;
use tokio_util::sync::CancellationToken;

use crate::{
    types::{BlockEvent, SidechainNumber},
    validator::Validator,
};

#[derive(Clone, Debug, clap::Args)]
pub struct ShieldedConfig {
    /// Follow Shielded CSV on this sidechain slot. Deposits to the slot
    /// become issuance. Unset: Shielded CSV is off.
    #[arg(long = "shielded-slot")]
    pub slot: Option<u8>,
    /// Serve the `shielded_*` JSON-RPC methods on this address.
    #[arg(long = "shielded-rpc-addr", default_value = "127.0.0.1:8124")]
    pub rpc_addr: SocketAddr,
    /// Keep accumulator values of reorganised blocks for this many blocks,
    /// so wallets can prove payments that depended on them a no-op.
    #[arg(long = "shielded-archive-retention", default_value_t = scsv_node::store::DEFAULT_RETENTION)]
    pub archive_retention: u64,
}

/// Compact the journal once it holds this many disconnect records.
const COMPACT_AFTER_DISCONNECTS: usize = 64;

#[derive(Debug, Diagnostic, Error)]
pub enum Error {
    #[error(transparent)]
    ChainDiff(#[from] crate::validator::error::ChainDiff),
    #[error("`getblock {block_hash}` failed")]
    GetBlock {
        block_hash: BlockHash,
        #[source]
        source: bitcoin_jsonrpsee::jsonrpsee::core::ClientError,
    },
    #[error("Shielded CSV node out of step with the validator")]
    Node(#[from] NodeError),
    #[error("Shielded CSV journal")]
    Store(#[from] StoreError),
    #[error("failed to create the Shielded CSV data directory `{}`", path.display())]
    CreateDir {
        path: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("disconnecting {expected}, but the Shielded CSV tip is {actual}")]
    DisconnectMismatch {
        expected: BlockHash,
        actual: BlockHash,
    },
    #[error("failed to serve Shielded CSV RPC on {addr}")]
    Serve {
        addr: SocketAddr,
        #[source]
        source: std::io::Error,
    },
}

/// Shielded CSV state for one slot, shared by the sync task and the RPC.
#[derive(Clone)]
pub struct Shielded {
    slot: SidechainNumber,
    node: Arc<RwLock<NodeStore>>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Info {
    pub slot: u8,
    pub tip: Option<BlockHash>,
    pub height: Option<u32>,
    /// Nullifier accumulator value, hex.
    pub acc_value: String,
}

impl Shielded {
    /// Opens (or creates) the journal for `slot` in `dir` and replays it.
    pub fn open(slot: SidechainNumber, dir: &Path, retention: u64) -> Result<Self, Error> {
        std::fs::create_dir_all(dir).map_err(|source| Error::CreateDir {
            path: dir.to_owned(),
            source,
        })?;
        let path = dir.join(format!("slot-{}.journal", slot.0));
        let mut store = match NodeStore::open_with(&path, retention) {
            Ok((store, report)) => {
                if report.truncated_bytes > 0 {
                    tracing::warn!(
                        bytes = report.truncated_bytes,
                        "Shielded CSV: cut a torn or corrupt tail off the journal"
                    );
                }
                tracing::info!(
                    path = %path.display(),
                    connects = report.connects,
                    disconnects = report.disconnects,
                    archived = report.archived,
                    pruned = report.pruned,
                    tip = ?store.node().tip(),
                    "Shielded CSV: replayed the journal"
                );
                store
            }
            Err(
                err @ (StoreError::Replay { .. }
                | StoreError::Malformed { .. }
                | StoreError::NotJournal(_)),
            ) => {
                tracing::warn!(
                    error = %crate::errors::ErrorChain::new(&err),
                    path = %path.display(),
                    "Shielded CSV: discarding the journal; rebuilding from the activation height"
                );
                std::fs::remove_file(&path).ok();
                NodeStore::open_with(&path, retention)?.0
            }
            Err(err) => return Err(err.into()),
        };
        if store.disconnect_records() > 0 {
            Self::compact(&mut store)?;
        }
        Ok(Self {
            slot,
            node: Arc::new(RwLock::new(store)),
        })
    }

    fn compact(store: &mut NodeStore) -> Result<(), Error> {
        let (old, new) = store.compact()?;
        tracing::info!(
            old_bytes = old,
            new_bytes = new,
            "Shielded CSV: compacted the journal"
        );
        Ok(())
    }

    pub fn info(&self) -> Info {
        let store = self.node.read();
        let tip = store.node().tip();
        Info {
            slot: self.slot.0,
            tip: tip.map(|(hash, _)| hash),
            height: tip.map(|(_, height)| height),
            acc_value: hex::encode(store.node().acc_value()),
        }
    }

    /// Read access to the node, for proofs.
    pub fn with_node<R>(&self, f: impl FnOnce(&Node) -> R) -> R {
        f(self.node.read().node())
    }

    /// Brings the node up to the validator's tip. Returns the number of
    /// blocks connected, or `None` if the validator is not synced.
    pub async fn sync_once(
        &self,
        validator: &Validator,
        client: &HttpClient,
    ) -> Result<Option<usize>, Error> {
        let cursor = self.node.read().node().tip().map(|(hash, _)| hash);
        let Some(diff) = validator.chain_diff(cursor)? else {
            return Ok(None);
        };
        if cursor == Some(diff.tip) {
            return Ok(Some(0));
        }
        if diff.rebuilt {
            tracing::info!(
                ?cursor,
                "Shielded CSV: rebuilding from the activation height"
            );
            self.node.write().reset()?;
        }
        for block_hash in &diff.disconnected {
            let actual = self.node.write().disconnect_tip()?;
            if actual != *block_hash {
                return Err(Error::DisconnectMismatch {
                    expected: *block_hash,
                    actual,
                });
            }
            tracing::debug!(%block_hash, "Shielded CSV: disconnected");
        }
        let first_height = diff.tip_height + 1 - diff.connected.len() as u32;
        for ((block_hash, block_info), height) in diff.connected.iter().zip(first_height..) {
            // Fetch outside the lock.
            let block = client
                .get_block(*block_hash, U8Witness::<0>)
                .await
                .map_err(|source| Error::GetBlock {
                    block_hash: *block_hash,
                    source,
                })?
                .0;
            let deposits = block_info.events.iter().filter_map(|event| match event {
                BlockEvent::Deposits(deposits) => deposits
                    .get(&self.slot)
                    .map(|d| (d.outpoint, d.address.clone(), d.value)),
                BlockEvent::SidechainProposal { .. } | BlockEvent::WithdrawalBundle(_) => None,
            });
            let items = scsv_node::block_items(&block, deposits);
            let summary: ConnectSummary = self.node.write().connect_block(
                height,
                *block_hash,
                block.header.prev_blockhash,
                &items,
            )?;
            if summary != ConnectSummary::default() && !items.is_empty() {
                tracing::info!(
                    %block_hash,
                    height,
                    nullifiers = summary.nullifiers_inserted,
                    duplicates = summary.nullifiers_duplicate,
                    invalid_aggregates = summary.aggregates_invalid,
                    deposits = summary.deposits_inserted,
                    "Shielded CSV: connected"
                );
            }
        }
        {
            let mut store = self.node.write();
            store.sync()?;
            if store.disconnect_records() >= COMPACT_AFTER_DISCONNECTS {
                Self::compact(&mut store)?;
            }
        }
        Ok(Some(diff.connected.len()))
    }

    /// Follows the validator until cancelled: syncs on every validator event,
    /// and every few seconds in case an event was missed.
    pub async fn run(
        self,
        validator: Validator,
        client: HttpClient,
        cancel: CancellationToken,
    ) -> Result<(), Error> {
        let mut events = std::pin::pin!(validator.subscribe_events());
        loop {
            match self.sync_once(&validator, &client).await {
                Ok(_) => (),
                // Transient: the node may lag the validator for a moment.
                Err(err @ Error::GetBlock { .. }) => {
                    tracing::warn!(error = %crate::errors::ErrorChain::new(&err), "Shielded CSV sync");
                }
                Err(err) => return Err(err),
            }
            tokio::select! {
                () = cancel.cancelled() => return Ok(()),
                _ = events.next() => (),
                () = tokio::time::sleep(Duration::from_secs(5)) => (),
            }
        }
    }

    /// The `shielded_*` JSON-RPC methods: `shielded_getinfo` here, the rest
    /// from `scsv_node::rpc`, each answered under one read lock.
    pub fn rpc_module(&self) -> RpcModule<Self> {
        let mut module = RpcModule::new(self.clone());
        module
            .register_method("shielded_getinfo", |_, ctx, _| {
                serde_json::to_value(ctx.info()).expect("Info serializes")
            })
            .expect("method names are unique");
        for &method in scsv_node::rpc::METHODS {
            module
                .register_method(method, move |params, ctx, _| {
                    let params: serde_json::Value = match params.as_str() {
                        None => serde_json::Value::Array(Vec::new()),
                        Some(_) => params.parse()?,
                    };
                    ctx.with_node(|node| scsv_node::rpc::handle(node, method, params))
                        .map_err(|err| {
                            ErrorObjectOwned::owned(err.code(), err.to_string(), None::<()>)
                        })
                })
                .expect("method names are unique");
        }
        module
    }

    pub async fn serve_rpc(&self, addr: SocketAddr) -> Result<ServerHandle, Error> {
        let server = Server::builder()
            .build(addr)
            .await
            .map_err(|source| Error::Serve { addr, source })?;
        tracing::info!("Listening for Shielded CSV JSON-RPC on {addr}");
        Ok(server.start(self.rpc_module()))
    }
}
