//! The few Esplora calls a seller makes: find its bond's funding, prove it
//! once confirmed, check whether its lock has passed, find the sweeps of
//! it waiting to confirm, and broadcast its sweep. Buyers never call it.
//! Each call tries the configured servers in order.
use super::script::Prevout;
use anyhow::{Context, Result, anyhow, ensure};
use async_trait::async_trait;
use bitcoin::{Network, OutPoint, Transaction, Txid, consensus, merkle_tree::MerkleBlock};
use serde::{Deserialize, de::DeserializeOwned};
use std::time::Duration;

/// Public Esplora servers used when the operator configures none.
pub fn default_servers(network: Network) -> Vec<String> {
    let servers: &[&str] = match network {
        Network::Bitcoin => &["https://mempool.space/api", "https://blockstream.info/api"],
        Network::Testnet => &[
            "https://mempool.space/testnet/api",
            "https://blockstream.info/testnet/api",
        ],
        Network::Testnet4 => &["https://mempool.space/testnet4/api"],
        Network::Signet => &["https://mempool.space/signet/api"],
        _ => &[],
    };
    servers.iter().map(|server| (*server).to_owned()).collect()
}

#[derive(Clone, Debug, Deserialize)]
pub struct Status {
    pub confirmed: bool,
    #[serde(default)]
    pub block_hash: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Utxo {
    pub txid: String,
    pub vout: u32,
    pub value: u64,
    pub status: Status,
}

#[derive(Deserialize)]
struct Block {
    mediantime: u64,
}

/// A transaction as Esplora describes it.
#[derive(Deserialize)]
struct Described {
    txid: String,
    vin: Vec<Input>,
    vout: Vec<Output>,
    weight: u64,
    fee: u64,
}

#[derive(Deserialize)]
struct Input {
    txid: String,
    vout: u32,
    /// Absent for a coinbase input.
    #[serde(default)]
    prevout: Option<Output>,
}

#[derive(Deserialize)]
struct Output {
    #[serde(default)]
    scriptpubkey_address: Option<String>,
    value: u64,
}

#[derive(Deserialize)]
struct Outspend {
    spent: bool,
}

/// A transaction waiting to confirm that spends from an address.
#[derive(Debug, PartialEq, Eq)]
pub struct Pending {
    pub txid: Txid,
    /// The outputs it spends at the address.
    pub spends: Vec<Prevout>,
    pub fee_sat: u64,
    pub rate_sat_vb: u64,
    /// What its first output pays, and to which address.
    pub value_sat: u64,
    pub destination: Option<String>,
}

/// The chain as the seller sees it; Esplora in production.
#[async_trait]
pub trait Chain: Send + Sync {
    async fn utxos(&self, address: &str) -> Result<Vec<Utxo>>;
    async fn transaction(&self, txid: &Txid) -> Result<Transaction>;
    /// The merkleblock that shows `txid` in its block.
    async fn merkle_block(&self, txid: &Txid) -> Result<MerkleBlock>;
    /// The transactions waiting to confirm that spend from `address`. Their
    /// spends drop out of `utxos`.
    async fn pending(&self, address: &str) -> Result<Vec<Pending>>;
    /// Whether nothing, confirmed or not, spends `outpoint`.
    async fn unspent(&self, outpoint: &OutPoint) -> Result<bool>;
    /// The tip's median time past, which a CLTV lock is checked against.
    async fn median_time_past(&self) -> Result<u64>;
    /// Sat/vB for confirmation within about `target` blocks.
    async fn fee_rate(&self, target: u16) -> Result<f64>;
    async fn broadcast(&self, tx: &Transaction) -> Result<()>;
}

pub struct Esplora {
    client: reqwest::Client,
    servers: Vec<String>,
}

impl Esplora {
    pub fn new(servers: Vec<String>) -> Result<Self> {
        ensure!(!servers.is_empty(), "no Esplora server is configured");
        Ok(Self {
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(8))
                .build()?,
            // Paths start with a slash.
            servers: servers
                .into_iter()
                .map(|server| server.trim_end_matches('/').to_owned())
                .collect(),
        })
    }

    /// What `query` gets from the first server that serves it: one that
    /// fails, does not know the answer yet, or answers what `query`
    /// refuses, is passed over for the next.
    async fn first<T, F, Fut>(&self, what: &str, query: F) -> Result<T>
    where
        F: Fn(String) -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        let mut last = anyhow!("no Esplora server answered");
        for server in &self.servers {
            match query(server.clone()).await {
                Ok(answer) => return Ok(answer),
                Err(error) => last = error.context(format!("{server}{what}")),
            }
        }
        Err(last)
    }

    /// `path` from `server`.
    async fn fetch(&self, server: &str, path: &str) -> Result<String> {
        let response = self.client.get(format!("{server}{path}")).send().await?;
        Ok(response.error_for_status()?.text().await?)
    }

    /// `path` as `decode` reads it, from the first server whose answer it
    /// accepts.
    async fn get<T>(&self, path: &str, decode: impl Fn(&str) -> Result<T>) -> Result<T> {
        let decode = &decode;
        self.first(path, move |server| async move {
            decode(&self.fetch(&server, path).await?)
        })
        .await
    }

    async fn json<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        self.get(path, |body| Ok(serde_json::from_str(body)?)).await
    }
}

#[async_trait]
impl Chain for Esplora {
    async fn utxos(&self, address: &str) -> Result<Vec<Utxo>> {
        self.json(&format!("/address/{address}/utxo")).await
    }

    async fn transaction(&self, txid: &Txid) -> Result<Transaction> {
        self.get(&format!("/tx/{txid}/hex"), |hex| {
            let tx: Transaction = consensus::encode::deserialize_hex(hex.trim())?;
            ensure!(
                tx.compute_txid() == *txid,
                "the server sent another transaction"
            );
            Ok(tx)
        })
        .await
    }

    async fn merkle_block(&self, txid: &Txid) -> Result<MerkleBlock> {
        self.get(&format!("/tx/{txid}/merkleblock-proof"), |hex| {
            Ok(consensus::encode::deserialize_hex(hex.trim())?)
        })
        .await
    }

    async fn pending(&self, address: &str) -> Result<Vec<Pending>> {
        // A server lists at most 50, so payments to the address waiting to
        // confirm, such as dust, can hide a sweep until they confirm.
        self.get(&format!("/address/{address}/txs/mempool"), |body| {
            spending(serde_json::from_str(body)?, address)
        })
        .await
    }

    async fn unspent(&self, outpoint: &OutPoint) -> Result<bool> {
        let outspend: Outspend = self
            .json(&format!("/tx/{}/outspend/{}", outpoint.txid, outpoint.vout))
            .await?;
        Ok(!outspend.spent)
    }

    async fn median_time_past(&self) -> Result<u64> {
        // Both from one server, as another may not know its tip yet.
        self.first("/blocks/tip", |server| async move {
            let tip = self.fetch(&server, "/blocks/tip/hash").await?;
            let block = self
                .fetch(&server, &format!("/block/{}", tip.trim()))
                .await?;
            Ok(serde_json::from_str::<Block>(&block)?.mediantime)
        })
        .await
    }

    async fn fee_rate(&self, target: u16) -> Result<f64> {
        self.get("/fee-estimates", |body| {
            let estimates: std::collections::BTreeMap<u16, f64> = serde_json::from_str(body)?;
            // The nearest target at or after the wanted one, else the latest.
            estimates
                .range(target..)
                .next()
                .or_else(|| estimates.iter().next_back())
                .map(|(_, rate)| *rate)
                .context("no fee estimate")
        })
        .await
    }

    /// Broadcasts through every server, so one that is down or refuses does
    /// not hold the transaction back; succeeds once any server accepts it.
    async fn broadcast(&self, tx: &Transaction) -> Result<()> {
        let body = consensus::encode::serialize_hex(tx);
        let mut accepted = false;
        let mut last = anyhow!("no Esplora server accepted the transaction");
        for server in &self.servers {
            let result = async {
                let response = self
                    .client
                    .post(format!("{server}/tx"))
                    .header("content-type", "text/plain")
                    .body(body.clone())
                    .send()
                    .await?;
                let status = response.status();
                let text = response.text().await.unwrap_or_default();
                ensure!(status.is_success(), "{status}: {}", text.trim());
                Ok(())
            }
            .await;
            match result {
                Ok(()) => accepted = true,
                Err(error) => last = error.context(format!("broadcast via {server}")),
            }
        }
        if accepted { Ok(()) } else { Err(last) }
    }
}

/// The transactions in `described` that spend from `address`.
fn spending(described: Vec<Described>, address: &str) -> Result<Vec<Pending>> {
    let mut pending = Vec::new();
    for tx in described {
        let mut spends = Vec::new();
        for input in &tx.vin {
            let Some(prevout) = &input.prevout else {
                continue;
            };
            if prevout.scriptpubkey_address.as_deref() == Some(address) {
                spends.push(Prevout {
                    outpoint: OutPoint::new(input.txid.parse()?, input.vout),
                    value_sat: prevout.value,
                });
            }
        }
        // A payment to the address spends nothing there.
        if spends.is_empty() {
            continue;
        }
        let first = tx.vout.first();
        pending.push(Pending {
            txid: tx.txid.parse()?,
            spends,
            fee_sat: tx.fee,
            rate_sat_vb: tx.fee.div_ceil(tx.weight.div_ceil(4).max(1)),
            value_sat: first.map_or(0, |output| output.value),
            destination: first.and_then(|output| output.scriptpubkey_address.clone()),
        });
    }
    Ok(pending)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::hashes::Hash;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// An HTTP server answering each listed path with its status and body,
    /// and anything else with 404.
    async fn serve(routes: Vec<(String, u16, String)>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = vec![0; 8192];
                let read = stream.read(&mut request).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..read]);
                let path = request.split_whitespace().nth(1).unwrap_or_default();
                let (status, body) = routes
                    .iter()
                    .find(|(route, ..)| route == path)
                    .map_or((404, ""), |(_, status, body)| (*status, body.as_str()));
                let response = format!(
                    "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });
        format!("http://{address}")
    }

    fn route(
        path: impl Into<String>,
        status: u16,
        body: impl Into<String>,
    ) -> (String, u16, String) {
        (path.into(), status, body.into())
    }

    #[tokio::test]
    async fn an_address_lists_its_payments_and_a_missing_one_is_an_error() {
        let utxo = r#"[{"txid":"aa","vout":1,"value":50000,"status":{"confirmed":false}}]"#;
        let server = serve(vec![route("/address/paid/utxo", 200, utxo)]).await;
        let esplora = Esplora::new(vec![server]).unwrap();
        let utxos = esplora.utxos("paid").await.unwrap();
        assert_eq!((utxos[0].vout, utxos[0].value), (1, 50_000));
        assert!(!utxos[0].status.confirmed);
        // A server that does not know the address must not look like an
        // unpaid one.
        assert!(esplora.utxos("unknown").await.is_err());
    }

    #[tokio::test]
    async fn a_failing_or_unknowing_server_is_skipped_for_the_next() {
        let path = "/address/paid/utxo";
        let down = serve(vec![route(path, 500, "")]).await;
        let behind = serve(vec![]).await;
        let up = serve(vec![route(path, 200, "[]")]).await;
        // A trailing slash on a server makes no difference.
        let esplora = Esplora::new(vec![down, behind.clone(), format!("{up}/")]).unwrap();
        assert!(esplora.utxos("paid").await.unwrap().is_empty());
        // Missing on one server and failing on another is an error, not an
        // address the chain does not know.
        let down = serve(vec![route("/address/paid/txs/mempool", 500, "")]).await;
        let esplora = Esplora::new(vec![down, behind]).unwrap();
        assert!(esplora.pending("paid").await.is_err());
    }

    #[tokio::test]
    async fn a_transaction_and_its_merkleblock_are_read_and_checked() {
        let (tx, evidence) = crate::bond::evidence::tests::confirmed(1_900_000_000, 1_800_000_000);
        let txid = tx.compute_txid();
        let block: MerkleBlock = consensus::deserialize(&base64_decode(&evidence.block)).unwrap();
        let server = serve(vec![
            route(
                format!("/tx/{txid}/hex"),
                200,
                consensus::encode::serialize_hex(&tx),
            ),
            route(
                format!("/tx/{txid}/merkleblock-proof"),
                200,
                consensus::encode::serialize_hex(&block),
            ),
        ])
        .await;
        let esplora = Esplora::new(vec![server.clone()]).unwrap();
        assert_eq!(esplora.transaction(&txid).await.unwrap(), tx);
        assert_eq!(esplora.merkle_block(&txid).await.unwrap(), block);

        // A server that answers with another transaction is caught.
        let other = Txid::from_byte_array([1; 32]);
        let liar = serve(vec![route(
            format!("/tx/{other}/hex"),
            200,
            consensus::encode::serialize_hex(&tx),
        )])
        .await;
        let error = Esplora::new(vec![liar])
            .unwrap()
            .transaction(&other)
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("another transaction"),
            "{error:#}"
        );
        // One whose answer is refused is passed over, like one that fails.
        let garbled = serve(vec![route(format!("/tx/{txid}/hex"), 200, "zz")]).await;
        let esplora = Esplora::new(vec![garbled, server]).unwrap();
        assert_eq!(esplora.transaction(&txid).await.unwrap(), tx);
    }

    #[tokio::test]
    async fn chain_time_fee_estimates_and_pending_spends_are_read() {
        let txid = |byte| Txid::from_byte_array([byte; 32]);
        // A sweep of two outputs at the address and one elsewhere, and a
        // payment to the address, which spends nothing there.
        let mempool = format!(
            r#"[{{"txid":"{}","weight":801,"fee":500,
                "vin":[{{"txid":"{}","vout":1,"prevout":{{"scriptpubkey_address":"bond","value":30000}}}},
                       {{"txid":"{}","vout":0,"prevout":{{"scriptpubkey_address":"other","value":9000}}}},
                       {{"txid":"{}","vout":2,"prevout":{{"scriptpubkey_address":"bond","value":20000}}}}],
                "vout":[{{"scriptpubkey_address":"home","value":58500}}]}},
               {{"txid":"{}","weight":400,"fee":200,
                "vin":[{{"txid":"{}","vout":0,"prevout":{{"scriptpubkey_address":"wallet","value":60000}}}}],
                "vout":[{{"scriptpubkey_address":"bond","value":59800}}]}}]"#,
            txid(5),
            txid(1),
            txid(2),
            txid(3),
            txid(6),
            txid(4)
        );
        let server = serve(vec![
            route("/blocks/tip/hash", 200, "tip"),
            route("/block/tip", 200, r#"{"id":"tip","mediantime":1700000000}"#),
            route("/fee-estimates", 200, r#"{"1":20.5,"6":5.25,"144":1.5}"#),
            route("/address/bond/txs/mempool", 200, mempool),
            route(
                format!("/tx/{}/outspend/0", txid(1)),
                200,
                r#"{"spent":false}"#,
            ),
            route(
                format!("/tx/{}/outspend/1", txid(1)),
                200,
                format!(
                    r#"{{"spent":true,"txid":"{}","vin":0,"status":{{"confirmed":false}}}}"#,
                    txid(5)
                ),
            ),
        ])
        .await;
        let esplora = Esplora::new(vec![server.clone()]).unwrap();
        assert_eq!(esplora.median_time_past().await.unwrap(), 1_700_000_000);
        // The nearest target at or after the one asked for, else the latest.
        assert_eq!(esplora.fee_rate(6).await.unwrap(), 5.25);
        assert_eq!(esplora.fee_rate(3).await.unwrap(), 5.25);
        assert_eq!(esplora.fee_rate(500).await.unwrap(), 1.5);
        assert_eq!(
            esplora.pending("bond").await.unwrap(),
            vec![Pending {
                txid: txid(5),
                spends: vec![
                    Prevout {
                        outpoint: OutPoint::new(txid(1), 1),
                        value_sat: 30_000
                    },
                    Prevout {
                        outpoint: OutPoint::new(txid(3), 2),
                        value_sat: 20_000
                    },
                ],
                fee_sat: 500,
                rate_sat_vb: 3,
                value_sat: 58_500,
                destination: Some("home".to_owned()),
            }]
        );
        assert!(esplora.unspent(&OutPoint::new(txid(1), 0)).await.unwrap());
        assert!(!esplora.unspent(&OutPoint::new(txid(1), 1)).await.unwrap());
        assert!(esplora.unspent(&OutPoint::new(txid(1), 2)).await.is_err());

        // A server without estimates, or that cannot give its own tip's
        // block, is passed over: the tip and its block come from one server.
        let fresh = serve(vec![
            route("/fee-estimates", 200, "{}"),
            route("/blocks/tip/hash", 200, "ahead"),
        ])
        .await;
        let esplora = Esplora::new(vec![fresh, server]).unwrap();
        assert_eq!(esplora.fee_rate(6).await.unwrap(), 5.25);
        assert_eq!(esplora.median_time_past().await.unwrap(), 1_700_000_000);
    }

    #[tokio::test]
    async fn a_broadcast_succeeds_once_any_server_takes_it() {
        let (tx, _) = crate::bond::evidence::tests::confirmed(1_900_000_000, 1_800_000_000);
        let refuses = serve(vec![route("/tx", 400, "rejected")]).await;
        let takes = serve(vec![route("/tx", 200, "ok")]).await;
        Esplora::new(vec![refuses.clone(), takes])
            .unwrap()
            .broadcast(&tx)
            .await
            .unwrap();
        let error = Esplora::new(vec![refuses])
            .unwrap()
            .broadcast(&tx)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("rejected"), "{error:#}");
    }

    fn base64_decode(text: &str) -> Vec<u8> {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD
            .decode(text)
            .unwrap()
    }
}
