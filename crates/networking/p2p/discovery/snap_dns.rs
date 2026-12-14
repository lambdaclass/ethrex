//! One-shot EIP-1459 bootstrap for the signed Mainnet snap list.
//! Only traverse the ENR subtree. Delegated lists are outside this trust root.
use crate::{
    peer_table::{PeerTable, PeerTableServerProtocol as _},
    types::NodeRecord,
};
use data_encoding::{BASE32_NOPAD, BASE64URL_NOPAD};
use ethrex_crypto::keccak::keccak_hash;
use ethrex_rlp::decode::RLPDecode;
use futures::{StreamExt, stream};
use hickory_resolver::TokioResolver;
use rand::seq::SliceRandom;
use secp256k1::{Message, PublicKey, SECP256K1, ecdsa::Signature};
use std::{collections::HashSet, time::Duration};
use tracing::{debug, info};

const DOMAIN: &str = "snap.mainnet.ethdisco.net.";
// ethereum/discv4-dns-lists publisher key, also pinned by geth in params/bootnodes.go.
const KEY: &str = "AKA3AM6LPBYEUDMVNU3BSVQJ5AD45Y7YPOHJLEF6W26QOE4VTUDPE";
const MAX_QUERIES: usize = 160;
const MAX_RECORDS: usize = 96;

fn valid_label(label: &str) -> bool {
    label.len() == 26 && BASE32_NOPAD.decode(label.as_bytes()).is_ok()
}

fn root_label<'a>(txt: &'a str, key: &str) -> Option<&'a str> {
    let (body, sig) = txt.split_once(" sig=")?;
    let sig = BASE64URL_NOPAD.decode(sig.as_bytes()).ok()?;
    if sig.len() != 65 || sig[64] > 1 {
        return None;
    }
    let key = PublicKey::from_slice(&BASE32_NOPAD.decode(key.as_bytes()).ok()?).ok()?;
    let message = Message::from_digest_slice(&keccak_hash(body.as_bytes())).ok()?;
    SECP256K1
        .verify_ecdsa(&message, &Signature::from_compact(&sig[..64]).ok()?, &key)
        .ok()?;
    let (enrs, tail) = body.strip_prefix("enrtree-root:v1 e=")?.split_once(" l=")?;
    let (links, seq) = tail.split_once(" seq=")?;
    seq.parse::<u64>().ok()?;
    (valid_label(enrs) && valid_label(links)).then_some(enrs)
}

fn matches_label(label: &str, txt: &str) -> bool {
    BASE32_NOPAD.encode(&keccak_hash(txt.as_bytes())[..16]) == label
}

fn candidate(txt: &str) -> Option<NodeRecord> {
    let bytes = BASE64URL_NOPAD
        .decode(txt.strip_prefix("enr:")?.as_bytes())
        .ok()?;
    if bytes.len() > 300 {
        return None;
    }
    let record = NodeRecord::decode(&bytes).ok()?;
    let pairs = record.pairs();
    let ip = pairs.ip?;
    let [a, b, c, _] = ip.octets();
    if a == 0
        || a >= 224
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_loopback()
        || ip.is_documentation()
        || (a == 100 && (64..=127).contains(&b))
        || (a == 198 && matches!(b, 18 | 19))
        || (a == 192 && b == 0 && c == 0)
        || pairs.tcp_port? == 0
        || pairs.udp_port == Some(0)
        || pairs.id.as_deref() != Some("v4")
        || pairs.eth.is_none()
        || !record.verify_signature()
    {
        return None;
    }
    Some(record)
}

async fn lookup(resolver: &TokioResolver, name: String) -> Vec<String> {
    let Ok(Ok(records)) =
        tokio::time::timeout(Duration::from_secs(2), resolver.txt_lookup(name)).await
    else {
        return Vec::new();
    };
    records
        .answers()
        .iter()
        .filter_map(|r| {
            let hickory_resolver::proto::rr::RData::TXT(txt) = &r.data else {
                return None;
            };
            String::from_utf8(txt.txt_data.concat()).ok()
        })
        .collect()
}

async fn walk(mut emit: impl FnMut(NodeRecord) -> bool) -> usize {
    let Ok(builder) = TokioResolver::builder_tokio() else {
        return 0;
    };
    let Ok(resolver) = builder.build() else {
        return 0;
    };
    let roots = lookup(&resolver, DOMAIN.into()).await;
    let Some(root) = roots.iter().find_map(|s| root_label(s, KEY)) else {
        return 0;
    };
    let mut pending = vec![root.to_owned()];
    let mut seen = HashSet::from([root.to_owned()]);
    let mut count = 0;
    let mut identities = HashSet::new();
    let mut budget = MAX_QUERIES;
    while !pending.is_empty() && budget > 0 {
        // Depth-first sampling reaches leaves even in large trees.
        let take = pending.len().min(8).min(budget);
        let batch = pending.split_off(pending.len() - take);
        budget -= take;
        let mut replies = stream::iter(batch)
            .map(|label| {
                let resolver = &resolver;
                async move {
                    lookup(resolver, format!("{label}.{DOMAIN}"))
                        .await
                        .into_iter()
                        .find(|txt| matches_label(&label, txt))
                }
            })
            .buffer_unordered(8);
        while let Some(reply) = replies.next().await {
            let Some(txt) = reply else { continue };
            if let Some(list) = txt.strip_prefix("enrtree-branch:") {
                let mut children = list
                    .split(',')
                    .filter(|label| valid_label(label) && seen.insert((*label).to_owned()))
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                children.shuffle(&mut rand::thread_rng());
                pending.extend(children);
            } else if let Some(record) = candidate(&txt)
                && identities.insert(record.pairs().secp256k1)
            {
                count += 1;
                if !emit(record) || count >= MAX_RECORDS {
                    return count;
                }
            }
        }
    }
    count
}

pub(crate) async fn bootstrap(table: PeerTable) {
    let mut submitted = 0;
    let task = walk(|record| {
        // Normal peer table admission verifies the ENR again and checks the fork.
        if table.new_contact_records(vec![record]).is_err() {
            return false;
        }
        submitted += 1;
        true
    });
    if tokio::time::timeout(Duration::from_secs(15), task)
        .await
        .is_err()
    {
        debug!("Snap DNS bootstrap reached its time budget");
    }
    info!(submitted, "Snap DNS bootstrap finished");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authenticates_root_and_branch() {
        let signer = secp256k1::SecretKey::from_byte_array(&[42; 32]).unwrap();
        let key = BASE32_NOPAD.encode(&PublicKey::from_secret_key(SECP256K1, &signer).serialize());
        let branch = "enrtree-branch:2XS2367YHAXJFGLZHVAWLQD4ZY,H4FHT4B454P6UXFD7JCYQ5PWDY,MHTDO6TMUBRIA2XWG5LUDACK24";
        let body =
            "enrtree-root:v1 e=JWXYDBPXYWG6FX3GMDIBFA6CJ4 l=C7HRFPF3BLGF3YR4DY5KX3SMBE seq=1";
        let msg = Message::from_digest_slice(&keccak_hash(body.as_bytes())).unwrap();
        let (id, sig) = SECP256K1
            .sign_ecdsa_recoverable(&msg, &signer)
            .serialize_compact();
        let mut sig = sig.to_vec();
        sig.push(i32::from(id) as u8);
        let txt = format!("{body} sig={}", BASE64URL_NOPAD.encode(&sig));
        let label = root_label(&txt, &key).unwrap();
        assert!(matches_label(label, branch));
        assert!(!matches_label(label, &branch[..branch.len() - 1]));
        assert!(root_label(&txt, KEY).is_none());
        assert!(root_label(&txt.replace("seq=1", "seq=2"), &key).is_none());
        assert!(root_label("", &key).is_none());
        assert!(candidate("enr:AAAA").is_none());
    }

    #[tokio::test]
    #[ignore = "uses the system DNS resolver, never connects to peers"]
    async fn signed_mainnet_list() {
        let start = std::time::Instant::now();
        let n = walk(|_| true).await;
        eprintln!(
            "authenticated_records={n} elapsed_ms={}",
            start.elapsed().as_millis()
        );
        assert!(n > 0);
    }
}
