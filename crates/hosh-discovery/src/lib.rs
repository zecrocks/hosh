//! Hosh Discovery - Server discovery and registration service.
//!
//! This crate discovers and registers new light wallet servers (BTC/ZEC) into
//! the monitoring system. It maintains static server lists and can also discover
//! servers dynamically.

use chrono::{DateTime, Utc};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::{env, error::Error, time::Duration};
use tokio::time;
use tracing::{error, info};

// Environment variable constants
const DEFAULT_DISCOVERY_INTERVAL: u64 = 3600; // 1 hour default

// ClickHouse configuration
struct ClickHouseConfig {
    url: String,
    user: String,
    password: String,
    database: String,
    client: reqwest::Client,
}

impl ClickHouseConfig {
    fn from_env() -> Self {
        let host = env::var("CLICKHOUSE_HOST").unwrap_or_else(|_| "chronicler".into());
        let port = env::var("CLICKHOUSE_PORT").unwrap_or_else(|_| "8123".into());
        let url = format!("http://{}:{}", host, port);
        info!("Configuring ClickHouse connection to {}", url);

        Self {
            url,
            user: env::var("CLICKHOUSE_USER").unwrap_or_else(|_| "hosh".into()),
            password: env::var("CLICKHOUSE_PASSWORD")
                .expect("CLICKHOUSE_PASSWORD environment variable must be set"),
            database: env::var("CLICKHOUSE_DB").unwrap_or_else(|_| "hosh".into()),
            client: reqwest::Client::new(),
        }
    }

    async fn execute_query(&self, query: &str) -> Result<String, Box<dyn Error>> {
        info!("Executing ClickHouse query");
        let response = self
            .client
            .post(&self.url)
            .basic_auth(&self.user, Some(&self.password))
            .header("Content-Type", "text/plain")
            .body(query.to_string())
            .send()
            .await?;

        let status = response.status();
        if !status.is_success() {
            let error_text = response.text().await?;
            error!(
                "ClickHouse query failed with status {}: {}",
                status, error_text
            );
            return Err(format!("ClickHouse query failed: {}", error_text).into());
        }

        let result = response.text().await?;
        info!("ClickHouse query executed successfully");
        Ok(result)
    }

    async fn target_exists(
        &self,
        module: &str,
        hostname: &str,
        port: u16,
    ) -> Result<bool, Box<dyn Error>> {
        let query = format!(
            "SELECT count() FROM {}.targets WHERE module = '{}' AND hostname = '{}' AND port = {}",
            self.database, module, hostname, port
        );
        let result = self.execute_query(&query).await?;
        Ok(result.trim().parse::<i64>()? > 0)
    }

    /// Remove ZEC targets that are no longer present in the static `ZEC_SERVERS` list.
    ///
    /// This makes the static list authoritative: deleting an entry from `ZEC_SERVERS`
    /// and redeploying is enough to drop it from the dashboard. User-submitted targets
    /// (`user_submitted = true`) are preserved, since they don't originate from this list.
    async fn cleanup_stale_targets(
        &self,
        current: &[(&str, u16, bool)],
    ) -> Result<(), Box<dyn Error>> {
        // Build the set of (hostname, port) tuples that should remain.
        let keep = current
            .iter()
            .map(|(host, port, _)| format!("('{}', {})", host, port))
            .collect::<Vec<_>>()
            .join(", ");

        // ClickHouse lightweight delete: remove any zec target not in the current list,
        // but never touch user-submitted servers.
        let query = format!(
            "DELETE FROM {}.targets WHERE module = 'zec' AND user_submitted = false AND (hostname, port) NOT IN ({})",
            self.database, keep
        );
        self.execute_query(&query).await?;
        info!("Cleaned up stale ZEC targets not in the static list");
        Ok(())
    }

    async fn insert_target(
        &self,
        module: &str,
        hostname: &str,
        port: u16,
        community: bool,
    ) -> Result<(), Box<dyn Error>> {
        if self.target_exists(module, hostname, port).await? {
            info!("Target already exists: {} {}:{}", module, hostname, port);
            return Ok(());
        }

        let query = format!(
            "INSERT INTO TABLE {}.targets (target_id, module, hostname, port, last_queued_at, last_checked_at, user_submitted, community) VALUES (generateUUIDv4(), '{}', '{}', {}, now64(3, 'UTC'), now64(3, 'UTC'), false, {})",
            self.database, module, hostname, port, community
        );
        self.execute_query(&query).await?;
        info!(
            "Successfully inserted target: {} {}:{} (community: {})",
            module, hostname, port, community
        );
        Ok(())
    }
}

// Static ZEC server configuration
// (hostname, port, is_community)
const ZEC_SERVERS: &[(&str, u16, bool)] = &[
    // Official zec.rocks servers
    ("zec.rocks", 443, false),
    ("ap.zec.rocks", 443, false),
    ("eu.zec.rocks", 443, false),
    ("na.zec.rocks", 443, false),
    ("sa.zec.rocks", 443, false),
    ("zcashd.zec.rocks", 443, false),
    ("zero.zec.rocks", 443, false),
    ("zaino.unsafe.zec.rocks", 443, false),
    ("zaino.testnet.unsafe.zec.rocks", 443, false),
    ("zcash.mysideoftheweb.com", 9067, false), // eZcash
    // Ywallet nodes
    ("lwd1.zcash-infra.com", 9067, false),
    ("lwd2.zcash-infra.com", 9067, false),
    ("lwd3.zcash-infra.com", 9067, false),
    ("lwd4.zcash-infra.com", 9067, false),
    ("lwd5.zcash-infra.com", 9067, false),
    ("lwd6.zcash-infra.com", 9067, false),
    ("lwd7.zcash-infra.com", 9067, false),
    ("lwd8.zcash-infra.com", 9067, false),
    //// Testnet servers
    ("testnet.zec.rocks", 443, false),
    ("lightwalletd.testnet.electriccoin.co", 9067, false),
    ("zcash.mysideoftheweb.com", 19067, false), // eZcash (Testnet)
    //// Tor nodes
    // Zec.rocks Mainnet (Zebra + Zaino, hidden service -> lightwalletd)
    // na-iah
    (
        "kxn4wla7i4rczcpn7ljbtmtq4gd4xhtx6f6hxpze7qbfmu66atwsneqd.onion",
        443,
        false,
    ),
    // na-jfk
    (
        "lzzfytqg24a7v6ejqh2q4ecaop6mf62gupvdimc4ryxeixtdtzxxjmad.onion",
        443,
        false,
    ),
    // eu-ams
    (
        "vzzwzsmru5ybxkfqxefojbmkh5gefzeixvquyonleujiemhr3dypzoid.onion",
        443,
        false,
    ),
    // sa-gru
    (
        "6fiyttjv3awhv6afdqeeerfxckdqlt6vejjsadeiqawnt7e3hxdcaxqd.onion",
        443,
        false,
    ),
    // Zec.rocks Mainnet (Zcashd + Lightwalletd)
    // na-lax
    (
        "ltefw7pqlslcst5n465kxwgqmb4wxwp7djvhzqlfwhh3wx53xzuwr2ad.onion",
        443,
        false,
    ),
    // Zec.rocks Testnet
    // eu-ams testnet
    (
        "gnsujqzqaepdmxjq4ixm74kapd7grp3j5selm7nsejz6ctxa3yx4q3yd.onion",
        443,
        false,
    ),
    // na-lax testnet
    (
        "ti64zsaj6w66um42o4nyjtstzg4zryqkph2c45x4bwfqhydxeznrfgad.onion",
        443,
        false,
    ),
    // eu-fra
    (
        "wu7vfvfd5bhdlnmzszr4axtdibrlbby5pdaszqnwuwnprzvt6ce4jmqd.onion",
        443,
        false,
    ),
    //// Community nodes
    // ("zaino.stakehold.rs", 443, true), // disabled for now because it's not responding
    // ("lightwalletd.stakehold.rs", 443, true), // disabled for now because it's not responding
    ("zeclwnode.mylabtest.vip", 9067, true),
    ("z.arounder.co", 9067, true),
    ("z.arounder.co", 443, true),
    ("zec.alexxiy.top", 9067, true),
    ("zec.alexxiy.top", 8137, true),
    ("z.dptr.capital", 9067, true),
    ("z.miscthings.casa", 9067, true),
    ("z.miscthings.casa", 443, true),
    ("zlw.nodemaster.link", 9067, true),
    ("light.myown.party", 443, true),
    ("znode.roamerx.win", 443, true),
    ("zec.leoninedao.org", 443, true),
    ("zec.bitchat.channel", 8443, true),
    ("zaino.netstable.stream", 443, true),
    ("chmodas.org", 443, true),
    ("zcash.rotko.net", 443, true), // zidecar (Zebra 6.1.0 + zidecar v0.8.1, --frost-relay + zidecar-rpc + lwd)
    ("lightwallet.netstable.stream", 9067, true),
    ("lwal.podev.name", 443, true),
    ("lwal.podev.name", 9067, true),
    ("zcash.johndo.men", 443, true),
    ("zwallet.techly.fyi", 443, true),
    ("zecapi.linkpc.net", 443, true),
    ("zw.run.place", 443, true),
    ("lightwallet.qzz.io", 443, true),
    ("zecrpc.dpdns.org", 443, true),
    ("carover0.xyz", 9067, true),
    ("lwd.z0n.jp", 443, true),
    ("ltwallet.netter.top", 9067, true),
    ("lzec.linked.sarl", 443, true),
    ("stroopwafel.observer", 9067, true),
    ("zcw.sererra.link", 9067, true),
    ("lightzec.dinks.pw", 443, true),
    ("zzz.stripest.online", 443, true),
    ("lightapi.justneedto.click", 9067, true),
    ("zecnode.sarl", 443, true),
    ("zcash-chainmatter.tailb19703.ts.net", 443, true),
    ("zecwal.sandycat.cc", 443, true),
    ("zec.visionx.bond", 9067, true),
    ("zc.craftor.website", 9067, true),
    ("light.tracier.space", 443, true),
    ("zcash.monster", 443, true),
    ("lwd.blakyniica.xyz", 443, true),
    ("zazser.magpie-forel.ts.net", 443, true),
    ("sn-hub.de", 9067, true),
    ("zec.geeking.cyou", 443, true),
    ("lwzec.formers.sbs", 443, true),
    ("z.netgates.xyz", 443, true),
    ("zprivacy.online", 443, true),
    ("coral-zec.tail69868c.ts.net", 443, true),
    ("znode.symptot.quest", 443, true),
    ("zeclight.renfa.skin", 9067, true),
    ("zcashrpc.work", 443, true),
    ("yers.dragonfish-mamba.ts.net", 443, true),
    ("myzec.cryptover.site", 443, true),
    ("w.optiontec.cfd", 443, true),
    ("zeclight.lol", 443, true),
    ("donatemezecfor.beer", 443, true),
    ("zc.verson.store", 443, true),
    ("lwz.ourwork.shop", 443, true),
    ("zcash.dontpanic.biz", 9067, true),
    ("z.networkx.icu", 443, true),
    ("lwd.zcashexplorer.app", 9067, true),
    ("vmi2886543.tail8e3e39.ts.net", 443, true),
    ("light.zcash.me", 443, true),
    ("zc.nettools.uno", 443, true),
    ("zwal.orderpeak.me", 443, true),
    ("lw.chponks.site", 443, true),
    ("zcash.sirius-sec.com", 8443, true),
    ("zecapi.online", 443, true),
    ("zec.rollrunner.info", 443, true),
    ("zecw.newfactor.biz", 443, true),
    ("webhighway.website", 443, true),
    ("l.encore.lat", 443, true),
    ("zcash1-vps2-dmz5.abanet-ca.net", 9067, true),
    ("zcashwalletapi.fun", 443, true),
    ("lightwallet.online", 443, true),
    ("zl.devopser.online", 443, true),
    ("zz.cryptmaster.xyz", 443, true),
    ("zcashlw.devshore.ovh", 443, true),
    ("z.devels.club", 443, true),
    ("api-zec.noderoller.cloud", 9067, true),
    ("zl.crendel.my", 443, true),
    ("lightwalletd.mainnet.cipherscan.app", 443, true),
    ("lwt.notmyf.art", 9067, true),
    ("zec.indahouse.me", 443, true),
    ("eu.zec.stardust.rest", 443, true),
    ("us.zec.stardust.rest", 443, true),
    ("node.zecwhales.online", 443, true),
    ("lwd.zecbhave.uk", 443, true),
    ("zec.intertake.click", 9067, true),
    ("zcash-in.space", 443, true),
    ("z.cryptpos.xyz", 443, true),
    ("l.ombie.cash", 443, true),
    ("z.ombie.cash", 443, true),
    ("lwd.bunny-zec.xyz", 443, true),
    ("zecdolprice.uk", 443, true),
    ("zec.topacio.trade", 443, true),
    ("node.manyrz.xyz", 443, true),
    ("znodo.edgarlenon.xyz", 443, true),
    ("zec.0xrpc.io", 443, true),
    ("zec-node.cakewallet.com", 443, true),
    ("lwd.forzcash.online", 9067, true),
    ("z3.deepikaw.xyz", 443, true),
    ("mainnet.lightwalletd-rs-beta.zecdev.org", 443, true),
    ("testnet.lightwalletd-rs-beta.zecdev.org", 443, true),
    ("shield.fastz.cash", 443, true),
    (
        "rqjlg3q7qul4i7ha2je3b4trp4o2xex5kwpxuzw75cltizyiwkh6s4ad.onion",
        443,
        true,
    ),
    (
        "ivlf2z6aksfi7h5yx2bs3osuppb2g3v5l7okdcvyo7yz3ghi7byw7ryd.onion",
        443,
        true,
    ),
    (
        "dwhlbgfoqklfq4xdzfjsrmnc7ez3tjg2eumqxtagvodyc3mqbbzpasad.onion",
        443,
        true,
    ),
    (
        "g6lktvfdemmrpxgcxtnsqsnmnnxgk73tsdaffugfhaery7ez6hiow5qd.onion",
        443,
        true,
    ),
    (
        "efpwohliiohcxhhmwpyk4jdikthukq45zzc6ra4zh67744kjr6ggukid.onion",
        443,
        true,
    ),
    (
        "eg2eip7gfarwgz6oiktsfhlzfeskxcamylyxar2mcjls3d4ruagtnyqd.onion",
        443,
        true,
    ),
    (
        "2j3hrucpqb42ei356v5mvydzy64qsqyq6ouep7fnrusbjehncue6ewqd.onion",
        9067,
        true,
    ),
    (
        "f2he6uomeww5leyp7ty5e7rvchbifoi6rqza5wqaf57onsix2mjzb6qd.onion",
        9067,
        true,
    ),
    (
        "a37xfcmfhtsmfyrw6a7tf7vkwom5xxowf653xtiftbof4kqyhgdjxfyd.onion",
        443,
        true,
    ),
    (
        "zqtk57xiouixon4yqycwbfgjq35xl6fge6yk67x6szqwmb2byyontjad.onion",
        9067,
        true,
    ),
    (
        "5dknmiftcqx6splom4bgwk6gkjqlaukootwwbriq4ee5p6liuljd6uid.onion",
        9067,
        true,
    ),
    (
        "sw53pam5tttshzjwlu6twehe6p44dytyuzgf5vc2ubj63sclejqctrad.onion",
        443,
        true,
    ),
];

#[derive(Debug, Deserialize)]
struct BtcServerDetails {
    #[serde(default)]
    s: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ServerData {
    host: String,
    port: u16,
    #[serde(default)]
    height: u64,
    #[serde(default)]
    status: String,
    error: Option<String>,
    last_updated: DateTime<Utc>,
    #[serde(default)]
    ping: f64,
    #[serde(default)]
    version: Option<String>,
}

async fn fetch_btc_servers(
) -> Result<std::collections::HashMap<String, BtcServerDetails>, Box<dyn Error>> {
    info!("Fetching BTC servers from Electrum repository...");
    let client = reqwest::Client::new();
    let response = client
        .get("https://raw.githubusercontent.com/spesmilo/electrum/refs/heads/master/electrum/chains/mainnet/servers.json")
        .timeout(Duration::from_secs(10))
        .send()
        .await?;

    let servers: std::collections::HashMap<String, BtcServerDetails> = response.json().await?;
    info!("Found {} BTC servers", servers.len());
    Ok(servers)
}

async fn get_server_details(
    client: &Client,
    host: &str,
    port: u16,
) -> Result<ServerData, Box<dyn Error>> {
    let start_time = std::time::Instant::now();
    let url = format!("http://{}:{}", host, port);

    let response = client
        .get(&url)
        .timeout(Duration::from_secs(5))
        .send()
        .await?;

    let ping = start_time.elapsed().as_secs_f64();
    let version = response
        .headers()
        .get("server")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    Ok(ServerData {
        host: host.to_string(),
        port,
        height: 0, // We'll get this from the server response in the future
        status: "active".to_string(),
        error: None,
        last_updated: Utc::now(),
        ping,
        version,
    })
}

async fn update_servers(
    client: &reqwest::Client,
    clickhouse: &ClickHouseConfig,
) -> Result<(), Box<dyn std::error::Error>> {
    // Process ZEC servers first
    info!("Processing {} ZEC servers...", ZEC_SERVERS.len());
    for (host, port, community) in ZEC_SERVERS {
        info!(
            "Processing ZEC server: {}:{} (community: {})",
            host, port, community
        );
        if !clickhouse.target_exists("zec", host, *port).await? {
            if let Err(e) = clickhouse
                .insert_target("zec", host, *port, *community)
                .await
            {
                error!("Failed to insert ZEC server {}:{}: {}", host, port, e);
            }
        } else {
            info!("ZEC server {}:{} already exists, skipping", host, port);
        }
    }

    // Remove any ZEC targets that have been dropped from the static list.
    if let Err(e) = clickhouse.cleanup_stale_targets(ZEC_SERVERS).await {
        error!("Failed to clean up stale ZEC targets: {}", e);
    }

    // Process BTC servers
    let btc_servers = fetch_btc_servers().await?;
    info!("Processing {} BTC servers...", btc_servers.len());
    for (host, details) in btc_servers {
        let port = details
            .s
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(50001);
        info!("Processing BTC server: {}:{}", host, port);

        if !clickhouse.target_exists("btc", &host, port).await? {
            // Try to get details but don't require success
            let details = get_server_details(client, &host, port).await;
            match details {
                Ok(_) => {
                    if let Err(e) = clickhouse.insert_target("btc", &host, port, false).await {
                        error!("Failed to insert BTC server {}:{}: {}", host, port, e);
                    }
                }
                Err(e) => {
                    // Still insert the target even if verification fails
                    info!(
                        "Could not verify BTC server {}:{}: {}, but inserting anyway",
                        host, port, e
                    );
                    if let Err(e) = clickhouse.insert_target("btc", &host, port, false).await {
                        error!("Failed to insert BTC server {}:{}: {}", host, port, e);
                    }
                }
            }
        } else {
            info!("BTC server {}:{} already exists, skipping", host, port);
        }
    }

    Ok(())
}

/// Run the discovery service.
///
/// This is the main entry point for the discovery service.
/// It periodically discovers and registers new servers in the database.
pub async fn run() -> Result<(), Box<dyn Error + Send + Sync>> {
    info!("Starting discovery service...");

    // Initialize ClickHouse client
    let clickhouse = ClickHouseConfig::from_env();
    let http_client = Client::new();
    info!("Initialized ClickHouse client");

    // Get discovery interval from environment or use default
    let discovery_interval = env::var("DISCOVERY_INTERVAL")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(DEFAULT_DISCOVERY_INTERVAL);

    info!("Discovery interval set to {} seconds", discovery_interval);

    loop {
        info!("Starting discovery cycle...");

        match update_servers(&http_client, &clickhouse).await {
            Ok(_) => info!("Discovery cycle completed successfully"),
            Err(e) => error!("Error during discovery cycle: {}", e),
        }

        info!(
            "Sleeping for {} seconds before next discovery cycle",
            discovery_interval
        );
        time::sleep(Duration::from_secs(discovery_interval)).await;
    }
}
