//! The few Esplora calls a seller makes: find its bond's funding and prove
//! it once confirmed. Buyers never call it. Each call tries the configured
//! servers in order.
use anyhow::{Result, anyhow, ensure};
use async_trait::async_trait;
use bitcoin::{Network, Transaction, Txid, consensus, merkle_tree::MerkleBlock};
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

/// The chain as the seller sees it; Esplora in production.
#[async_trait]
pub trait Chain: Send + Sync {
    async fn utxos(&self, address: &str) -> Result<Vec<Utxo>>;
    async fn transaction(&self, txid: &Txid) -> Result<Transaction>;
    /// The merkleblock that shows `txid` in its block.
    async fn merkle_block(&self, txid: &Txid) -> Result<MerkleBlock>;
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
        let esplora = Esplora::new(vec![down, behind, format!("{up}/")]).unwrap();
        assert!(esplora.utxos("paid").await.unwrap().is_empty());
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

    fn base64_decode(text: &str) -> Vec<u8> {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD
            .decode(text)
            .unwrap()
    }
}
