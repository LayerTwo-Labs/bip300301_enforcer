//! A replayed block-connect notification must not get a valid block
//! invalidated.
//!
//! On startup the enforcer subscribes to ZMQ and then asks for the best block.
//! A block connected in between is both synced to and still queued on the
//! stream, so it is connected a second time, on top of itself. That means the
//! enforcer's view is out of step, not that the block is invalid.
//!
//! An RPC proxy holds back the enforcer's first `getbestblockhash` until a
//! block has been mined, so that the race is hit every time.

use std::{sync::Arc, time::Duration};

use bitcoin::BlockHash;
use jsonrpsee::{core::client::ClientT as _, rpc_params};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream, tcp},
    sync::OnceCell,
    task::JoinSet,
};

use crate::{
    block_verdict::wait_for_enforcer_tip_hash,
    setup::{
        PostSetup, best_block_hash, generate_empty_block, restart_enforcer_with_defaults,
        wait_for_enforcer_log, wait_until,
    },
    util::{AbortOnDrop, BitcoindClient},
};

pub const TEST_NAME: &str = "replayed_block_connect";

const BEST_BLOCK_REQUEST: &[u8] = b"\"getbestblockhash\"";

/// Subscribing returns before bitcoind has processed the subscription, and a
/// block mined before then is never queued.
const ZMQ_SUBSCRIPTION_GRACE: Duration = Duration::from_secs(1);

/// Mines one block, the first time the enforcer asks for the best block.
struct BlockInjector {
    bitcoind: BitcoindClient,
    coinbase_address: String,
    injected: OnceCell<BlockHash>,
}

impl BlockInjector {
    async fn inject_once(&self) -> anyhow::Result<()> {
        let _block_hash = self
            .injected
            .get_or_try_init(|| async {
                tokio::time::sleep(ZMQ_SUBSCRIPTION_GRACE).await;
                generate_empty_block(&self.bitcoind, &self.coinbase_address).await
            })
            .await?;
        Ok(())
    }
}

async fn forward_requests(
    mut enforcer: tcp::OwnedReadHalf,
    mut node: tcp::OwnedWriteHalf,
    injector: &BlockInjector,
) -> anyhow::Result<()> {
    let mut chunk = [0; 8192];
    // Keeps the end of the previous chunk, in case a request spans two reads
    let mut window = Vec::new();
    loop {
        let len = enforcer.read(&mut chunk).await?;
        if len == 0 {
            return Ok(node.shutdown().await?);
        }
        window.extend_from_slice(&chunk[..len]);
        if window
            .windows(BEST_BLOCK_REQUEST.len())
            .any(|bytes| bytes == BEST_BLOCK_REQUEST)
        {
            injector.inject_once().await?;
        }
        let keep_from = window.len().saturating_sub(BEST_BLOCK_REQUEST.len() - 1);
        window.drain(..keep_from);
        node.write_all(&chunk[..len]).await?;
    }
}

async fn proxy_connection(
    enforcer: TcpStream,
    node_port: u16,
    injector: Arc<BlockInjector>,
) -> anyhow::Result<()> {
    let node = TcpStream::connect(("127.0.0.1", node_port)).await?;
    let (enforcer_read, mut enforcer_write) = enforcer.into_split();
    let (mut node_read, node_write) = node.into_split();
    let forward_responses = async {
        tokio::io::copy(&mut node_read, &mut enforcer_write).await?;
        Ok(enforcer_write.shutdown().await?)
    };
    tokio::try_join!(
        forward_requests(enforcer_read, node_write, &injector),
        forward_responses
    )?;
    Ok(())
}

async fn run_proxy(listener: TcpListener, node_port: u16, injector: Arc<BlockInjector>) {
    let mut connections = JoinSet::new();
    while let Ok((enforcer, _addr)) = listener.accept().await {
        let injector = injector.clone();
        connections.spawn(async move {
            if let Err(err) = proxy_connection(enforcer, node_port, injector).await {
                tracing::warn!("RPC proxy connection failed: {err:#}");
            }
        });
    }
}

async fn is_on_active_chain(
    bitcoind: &BitcoindClient,
    block_hash: BlockHash,
) -> anyhow::Result<bool> {
    let header: serde_json::Value = bitcoind
        .request("getblockheader", rpc_params![block_hash])
        .await?;
    let confirmations = header["confirmations"]
        .as_i64()
        .ok_or_else(|| anyhow::anyhow!("getblockheader: missing confirmations"))?;
    Ok(confirmations > 0)
}

pub async fn test_replayed_block_connect(mut post_setup: PostSetup) -> anyhow::Result<()> {
    let synced_tip = best_block_hash(&post_setup.bitcoind_client).await?;
    wait_for_enforcer_tip_hash(&post_setup, synced_tip).await?;
    post_setup.kill_enforcer().await?;

    let injector = Arc::new(BlockInjector {
        bitcoind: post_setup.bitcoind_client.clone(),
        coinbase_address: post_setup.receive_address.to_string(),
        injected: OnceCell::new(),
    });
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let proxy_port = listener.local_addr()?.port();
    let _proxy: AbortOnDrop<()> =
        tokio::spawn(run_proxy(listener, post_setup.rpc_port, injector.clone())).into();
    post_setup.rpc_port = proxy_port;
    restart_enforcer_with_defaults(&mut post_setup).await?;

    let _log = wait_for_enforcer_log(
        &post_setup.directories.enforcer_dir,
        "the enforcer to connect the injected block a second time",
        |log| log.contains("chain tip is not parent of incoming block"),
    )
    .await?;
    let injected = *injector
        .injected
        .get()
        .ok_or_else(|| anyhow::anyhow!("no block was injected"))?;

    // Either the enforcer follows the chain past the injected block, or it has
    // had the node drop it.
    let bitcoind = &post_setup.bitcoind_client;
    let descendant = generate_empty_block(bitcoind, &post_setup.mining_address.to_string()).await?;
    tokio::select! {
        res = wait_for_enforcer_tip_hash(&post_setup, descendant) => res?,
        res = wait_until("the injected block to leave the active chain", || async {
            Ok(!is_on_active_chain(bitcoind, injected).await?)
        }) => res?,
    }
    anyhow::ensure!(
        is_on_active_chain(bitcoind, injected).await?,
        "the enforcer invalidated the valid block `{injected}` after its \
         connect notification was replayed"
    );
    wait_for_enforcer_tip_hash(&post_setup, descendant).await
}
