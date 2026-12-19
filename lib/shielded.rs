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
//! every follower therefore has to agree on. State is in memory and is
//! rebuilt from that height on startup.

use std::{net::SocketAddr, sync::Arc, time::Duration};

use bitcoin::{BlockHash, OutPoint};
use bitcoin_jsonrpsee::{
    client::{GetBlockClient as _, U8Witness},
    jsonrpsee::http_client::HttpClient,
};
use futures::StreamExt as _;
use jsonrpsee::{
    RpcModule,
    server::{Server, ServerHandle},
    types::{ErrorObjectOwned, Params},
};
use miette::Diagnostic;
use parking_lot::RwLock;
use scsv_node::{ConnectSummary, Node, NodeError};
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
}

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
    node: Arc<RwLock<Node>>,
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
    pub fn new(slot: SidechainNumber) -> Self {
        Self {
            slot,
            node: Arc::new(RwLock::new(Node::new())),
        }
    }

    pub fn info(&self) -> Info {
        let node = self.node.read();
        let tip = node.tip();
        Info {
            slot: self.slot.0,
            tip: tip.map(|(hash, _)| hash),
            height: tip.map(|(_, height)| height),
            acc_value: hex::encode(node.acc_value()),
        }
    }

    /// Read access to the node, for proofs.
    pub fn with_node<R>(&self, f: impl FnOnce(&Node) -> R) -> R {
        f(&self.node.read())
    }

    /// Brings the node up to the validator's tip. Returns the number of
    /// blocks connected, or `None` if the validator is not synced.
    pub async fn sync_once(
        &self,
        validator: &Validator,
        client: &HttpClient,
    ) -> Result<Option<usize>, Error> {
        let cursor = self.node.read().tip().map(|(hash, _)| hash);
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
            *self.node.write() = Node::new();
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

    /// The `shielded_*` JSON-RPC methods.
    pub fn rpc_module(&self) -> RpcModule<Self> {
        let mut module = RpcModule::new(self.clone());
        let ok = |res: Result<(), jsonrpsee::core::RegisterMethodError>| {
            res.expect("method names are unique")
        };
        ok(module
            .register_method("shielded_getinfo", |_, ctx, _| {
                serde_json::to_value(ctx.info()).expect("Info serializes")
            })
            .map(drop));
        ok(module
            .register_method("shielded_getnullifier", |params, ctx, _| {
                let pk = hex32(&params, "public key")?;
                Ok::<_, ErrorObjectOwned>(ctx.with_node(|node| {
                    node.nullifier(&pk).map(|e| {
                        serde_json::json!({
                            "pk": hex::encode(e.pk),
                            "tx_comm": hex::encode(e.tx_comm),
                            "loc": hex::encode(e.loc),
                            "fee_acct_comm": hex::encode(e.fee_acct_comm.0),
                            "element": hex::encode(e.element()),
                        })
                    })
                }))
            })
            .map(drop));
        ok(module
            .register_method("shielded_getdeposit", |params, ctx, _| {
                let (txid, vout): (bitcoin::Txid, u32) = params.parse()?;
                let outpoint = OutPoint { txid, vout };
                Ok::<_, ErrorObjectOwned>(ctx.with_node(|node| {
                    node.deposit(&outpoint).map(|e| {
                        serde_json::json!({
                            "outpoint": e.outpoint.to_string(),
                            "address": hex::encode(e.address.0),
                            "value_sat": e.value.to_sat(),
                            "loc": hex::encode(e.loc),
                            "element": hex::encode(e.element()),
                        })
                    })
                }))
            })
            .map(drop));
        ok(module
            .register_method("shielded_isaccvaluehistoric", |params, ctx, _| {
                let v = hex32(&params, "accumulator value")?;
                Ok::<_, ErrorObjectOwned>(ctx.with_node(|node| node.is_historic(&v)))
            })
            .map(drop));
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

fn hex32(params: &Params<'_>, what: &str) -> Result<[u8; 32], ErrorObjectOwned> {
    let (s,): (String,) = params.parse()?;
    let invalid = || {
        ErrorObjectOwned::owned(
            jsonrpsee::types::error::INVALID_PARAMS_CODE,
            format!("{what} must be 32 bytes of hex"),
            None::<()>,
        )
    };
    let bytes = hex::decode(s).map_err(|_| invalid())?;
    <[u8; 32]>::try_from(bytes.as_slice()).map_err(|_| invalid())
}
