use std::{path::Path, time::Duration};

use bip300301_enforcer_lib::proto::mainchain_service::ValidatorServiceClient;
use connectrpc::client::{ClientConfig, HttpClient};
use futures::channel::mpsc;
use jsonrpsee::{core::client::ClientT as _, rpc_params};

use crate::{
    setup::{
        BitcoindKind, PreSetup, new_bitcoind, wait_for_bitcoind_ready, wait_for_port,
        wait_for_validator_synced,
    },
    util::Enforcer,
};

enum Corruption {
    /// Flip a byte in the block at this height
    Block(usize),
    /// Truncate `xor.dat` to 7 bytes
    XorKey,
}

pub async fn test_file_based_block_parser(setup: PreSetup) -> anyhow::Result<()> {
    sync_from_block_files(setup, None).await
}

/// Corrupt one block in a copy of the blocks dir that only the enforcer reads.
/// The corrupt block still decodes, so only a commitment check catches it. The
/// enforcer must fall back to RPC, where bitcoind serves its intact copy.
pub async fn test_file_based_block_parser_corrupt_block(setup: PreSetup) -> anyhow::Result<()> {
    sync_from_block_files(setup, Some(Corruption::Block(50))).await
}

/// A blocks dir whose `xor.dat` is not 8 bytes cannot be read. The enforcer
/// must fall back to RPC, as for any other unreadable blocks dir.
pub async fn test_file_based_block_parser_malformed_xor_key(setup: PreSetup) -> anyhow::Result<()> {
    sync_from_block_files(setup, Some(Corruption::XorKey)).await
}

/// SIGINT while the enforcer syncs from the blocks dir must stop that sync,
/// not wait for it to run to completion.
pub async fn test_file_based_block_parser_shutdown(setup: PreSetup) -> anyhow::Result<()> {
    const BLOCKS: usize = 5_000;
    const MAX_SHUTDOWN: Duration = Duration::from_secs(10);

    let (res_tx, _) = mpsc::unbounded::<anyhow::Result<()>>();
    let bitcoind = new_bitcoind(
        &setup.bin_paths,
        BitcoindKind::Patched,
        setup.directories.bitcoin_dir.clone(),
        &setup.reserved_ports,
        setup.network,
        None,
    )?;
    let first_bitcoind = bitcoind.spawn_command_with_args::<String, String, _, _, _>([], [], {
        let res_tx = res_tx.clone();
        move |err| {
            let _err: Result<(), _> = res_tx.unbounded_send(Err(err));
        }
    });
    let bitcoind_client = bitcoind.rpc_client()?;
    let () = wait_for_bitcoind_ready(&bitcoind_client).await?;

    tracing::info!("Generating {BLOCKS} blocks");
    let address = "bcrt1qrmxr2qc8eedpqw8wsdtg4spzkcmcs2adkrc9rh";
    for _ in 0..BLOCKS / 1_000 {
        let _blocks: Vec<String> = bitcoind_client
            .request("generatetoaddress", rpc_params![1_000, address])
            .await?;
    }

    // Flush the blocks to disk
    let _stop_output: String = bitcoind_client.request("stop", rpc_params![]).await?;
    drop(bitcoind_client);
    first_bitcoind.into_inner().await?;

    let _second_bitcoind = bitcoind.spawn_command_with_args::<String, String, _, _, _>([], [], {
        move |err| {
            let _err: Result<(), _> = res_tx.unbounded_send(Err(err));
        }
    });
    let () = wait_for_bitcoind_ready(&bitcoind.rpc_client()?).await?;

    let enforcer = Enforcer {
        path: setup.bin_paths.bip300301_enforcer()?.clone(),
        data_dir: setup.directories.enforcer_dir.clone(),
        enable_mempool: false,
        enable_wallet: false,
        enable_block_template_server: false,
        coinbase_recipient: None,
        node_mempool_dat: None,
        node_blocks_dir: Some(setup.directories.bitcoin_dir.join("regtest").join("blocks")),
        node_rpc_user: bitcoind.rpc_user.clone(),
        node_rpc_pass: bitcoind.rpc_pass.clone(),
        node_rpc_port: bitcoind.rpc_port,
        node_zmq_sequence_port: bitcoind.zmq_sequence_port,
        serve_grpc_port: setup.reserved_ports.enforcer_serve_grpc.port(),
        serve_rpc_port: setup.reserved_ports.enforcer_serve_rpc.port(),
        wallet_electrum_rpc_port: 0,
        wallet_electrum_http_port: 0,
    };
    let stdout_path = enforcer.data_dir.join("stdout.txt");
    let mut child = tokio::process::Command::new(&enforcer.path)
        .args(enforcer.command_args(Vec::<String>::new()))
        .stdout(std::fs::File::create(&stdout_path)?)
        .stderr(std::fs::File::create(enforcer.data_dir.join("stderr.txt"))?)
        .kill_on_drop(true)
        .spawn()?;
    let pid = child
        .id()
        .ok_or_else(|| anyhow::anyhow!("enforcer has no pid"))?;
    let stdout = || std::fs::read_to_string(&stdout_path).unwrap_or_default();

    tokio::time::timeout(Duration::from_secs(60), async {
        while !stdout().contains("Starting block sync from files") {
            if let Some(status) = child.try_wait()? {
                anyhow::bail!("enforcer exited before syncing from files: {status}");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        anyhow::Ok(())
    })
    .await
    .map_err(|_| anyhow::anyhow!("enforcer never started syncing from files"))??;

    tracing::info!("Sending SIGINT to the enforcer during block file sync");
    // SAFETY: `pid` is our own unreaped child.
    if unsafe { libc::kill(pid as libc::pid_t, libc::SIGINT) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let interrupted_at = std::time::Instant::now();
    let status = tokio::time::timeout(Duration::from_secs(300), child.wait())
        .await
        .map_err(|_| anyhow::anyhow!("enforcer still running 300s after SIGINT"))??;
    let shutdown = interrupted_at.elapsed();
    tracing::info!("enforcer exited with {status} {shutdown:?} after SIGINT");

    let stdout = stdout();
    if let Some(line) = stdout
        .lines()
        .find(|line| line.contains("Completed block sync from files"))
    {
        anyhow::bail!(
            "enforcer finished the block file sync instead of stopping it, exiting {shutdown:?} \
             after SIGINT: {line}"
        );
    }
    anyhow::ensure!(
        shutdown < MAX_SHUTDOWN,
        "enforcer took {shutdown:?} to exit after SIGINT"
    );
    Ok(())
}

fn copy_blocks_dir(from: &Path, to: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_blocks_dir(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

/// Flip the last byte of `raw_block` where it sits in `blk00000.dat`. For a
/// block with only a coinbase, that is the coinbase's `nLockTime`: the block
/// still decodes, but its merkle root no longer matches.
fn corrupt_block(blocks_dir: &Path, raw_block: &[u8]) -> anyhow::Result<()> {
    let xor_key = match std::fs::read(blocks_dir.join("xor.dat")) {
        Ok(key) => key,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => vec![0],
        Err(err) => return Err(err.into()),
    };
    let blk_path = blocks_dir.join("blk00000.dat");
    let mut blk = std::fs::read(&blk_path)?;
    let xor = |buf: &mut [u8]| {
        for (i, byte) in buf.iter_mut().enumerate() {
            *byte ^= xor_key[i % xor_key.len()];
        }
    };
    xor(&mut blk);
    let start = blk
        .windows(raw_block.len())
        .position(|window| window == raw_block)
        .ok_or_else(|| anyhow::anyhow!("block not found in {}", blk_path.display()))?;
    blk[start + raw_block.len() - 1] ^= 0x01;
    xor(&mut blk);
    std::fs::write(&blk_path, blk)?;
    Ok(())
}

async fn sync_from_block_files(
    setup: PreSetup,
    corruption: Option<Corruption>,
) -> anyhow::Result<()> {
    let (res_tx, _) = mpsc::unbounded::<anyhow::Result<()>>();

    let bitcoind = new_bitcoind(
        &setup.bin_paths,
        BitcoindKind::Patched,
        setup.directories.bitcoin_dir.clone(),
        &setup.reserved_ports,
        setup.network,
        None,
    )?;

    tracing::info!("Starting bitcoind for the first time");
    let first_bitcoind = bitcoind.spawn_command_with_args::<String, String, _, _, _>([], [], {
        let res_tx = res_tx.clone();
        move |err| {
            tracing::error!("Error starting bitcoind: {err:#}");
            let _err: Result<(), _> = res_tx.unbounded_send(Err(err));
        }
    });

    let bitcoind_client = bitcoind.rpc_client()?;

    let () = wait_for_bitcoind_ready(&bitcoind_client).await?;

    tracing::info!("Generating blocks");
    // just generate to a random regtest address. we don't actually need the coins!
    let address = "bcrt1qrmxr2qc8eedpqw8wsdtg4spzkcmcs2adkrc9rh";
    let generated_blocks: Vec<String> = bitcoind_client
        .request("generatetoaddress", rpc_params![100, address])
        .await?;

    let corrupt_raw_block = match corruption {
        Some(Corruption::Block(height)) => {
            let block_hex: String = bitcoind_client
                .request("getblock", rpc_params![&generated_blocks[height - 1], 0])
                .await?;
            Some(hex::decode(block_hex)?)
        }
        Some(Corruption::XorKey) | None => None,
    };

    // Flush the blocks to disk
    tracing::info!("Stopping bitcoind");
    let _stop_output: String = bitcoind_client.request("stop", rpc_params![]).await?;
    // An open connection keeps bitcoind serving `503`s through shutdown.
    drop(bitcoind_client);

    first_bitcoind.into_inner().await?;

    let node_blocks_dir = setup.directories.bitcoin_dir.join("regtest").join("blocks");
    let enforcer_blocks_dir = match (&corruption, &corrupt_raw_block) {
        (Some(Corruption::Block(_)), Some(raw_block)) => {
            let dir = setup.directories.base_dir.path().join("enforcer-blocks");
            copy_blocks_dir(&node_blocks_dir, &dir)?;
            corrupt_block(&dir, raw_block)?;
            dir
        }
        (Some(Corruption::XorKey), _) => {
            let dir = setup.directories.base_dir.path().join("enforcer-blocks");
            copy_blocks_dir(&node_blocks_dir, &dir)?;
            std::fs::write(dir.join("xor.dat"), [0; 7])?;
            dir
        }
        _ => node_blocks_dir,
    };

    // Restart bitcoind
    tracing::info!("Restarting bitcoind");
    let _second_bitcoind = bitcoind.spawn_command_with_args::<String, String, _, _, _>([], [], {
        let res_tx = res_tx.clone();
        move |err| {
            let _err: Result<(), _> = res_tx.unbounded_send(Err(err));
        }
    });

    let bitcoind_client = bitcoind.rpc_client()?;
    let () = wait_for_bitcoind_ready(&bitcoind_client).await?;

    let enforcer = Enforcer {
        path: setup.bin_paths.bip300301_enforcer()?.clone(),
        data_dir: setup.directories.enforcer_dir.clone(),
        enable_mempool: false,
        enable_wallet: false,
        enable_block_template_server: false,
        coinbase_recipient: None,
        node_mempool_dat: None,
        node_blocks_dir: Some(enforcer_blocks_dir),
        node_rpc_user: bitcoind.rpc_user,
        node_rpc_pass: bitcoind.rpc_pass,
        node_rpc_port: bitcoind.rpc_port,
        node_zmq_sequence_port: bitcoind.zmq_sequence_port,
        serve_grpc_port: setup.reserved_ports.enforcer_serve_grpc.port(),
        serve_rpc_port: setup.reserved_ports.enforcer_serve_rpc.port(),
        wallet_electrum_rpc_port: 0,
        wallet_electrum_http_port: 0,
    };

    // A bitcoind build that rebrands the P2P magic writes its own bytes as the
    // per-block prefix in blk*.dat. The parser takes them from `--fork`.
    tracing::info!("Starting enforcer");
    let _enforcer_task = enforcer.spawn_command_with_args(
        [(
            "RUST_LOG",
            "h2=info,hyper_util=info,jsonrpsee-client=debug,jsonrpsee-http=debug,connectrpc=debug,trace",
        )],
        Vec::<String>::new(),
        move |err| {
            let _err: Result<(), _> = res_tx.unbounded_send(Err(err));
        },
    );

    // Wait for enforcer gRPC port to open
    wait_for_port(
        "127.0.0.1",
        enforcer.serve_grpc_port,
        Duration::from_secs(10),
    )
    .await
    .map_err(|e| anyhow::anyhow!("Failed waiting for enforcer gRPC port: {e}"))?;

    // verify we were able to sync

    let uri: http::Uri = format!("http://127.0.0.1:{}", enforcer.serve_grpc_port).parse()?;
    let http = HttpClient::plaintext();
    let config = ClientConfig::new(uri);
    let client = ValidatorServiceClient::new(http, config);

    // The validator serves its tip while the JSON-RPC sync is still running,
    // which is where a block rejected by file sync ends up.
    let header_info = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let header_info = wait_for_validator_synced(&client).await?;
            if header_info.height as usize >= generated_blocks.len() {
                return anyhow::Ok(header_info);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await??;

    // Verify we were able to sync to the correct height
    assert_eq!(header_info.height, 100);
    assert_eq!(generated_blocks.len(), 100);
    assert_eq!(
        *generated_blocks.last().expect("no last block"),
        header_info
            .block_hash
            .into_option()
            .expect("no block hash")
            .hex
            .into_option()
            .expect("no hex")
            .value,
    );

    // Verify we did it by parsing the block files
    // Kinda cooky: do it by parsing the stdout file of the enforcer

    let stdout_lines = {
        let stdout = std::fs::read_to_string(setup.directories.enforcer_dir.join("stdout.txt"))?;
        stdout
            .split("\n")
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
    };

    let has_line = |needle: &str| stdout_lines.iter().any(|line| line.contains(needle));
    match corruption {
        None => assert!(has_line(
            "Completed block sync from files: 101 blocks processed"
        )),
        Some(Corruption::Block(_)) => {
            assert!(
                !has_line("Completed block sync from files"),
                "file sync connected a block whose body does not match its header"
            );
            assert!(has_line(
                "Block body does not match the commitments in its header and coinbase"
            ));
        }
        Some(Corruption::XorKey) => {
            anyhow::ensure!(
                !has_line("Panicked during execution"),
                "the enforcer panicked on a malformed xor.dat"
            );
            assert!(has_line("Error syncing blocks from blocks dir"));
        }
    }

    Ok(())
}
