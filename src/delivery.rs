//! Sends copied items to every peer: each peer in order, several peers at once.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use bytes::Bytes;
use tokio::sync::Semaphore;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::client::{CallError, Client};
use crate::node::Node;
use crate::protocol::{Answer, Offer};

/// An item on its way to peers.
pub struct Outgoing {
    pub offer: Offer,
    pub content: Bytes,
}

pub struct Delivery {
    node: Arc<Node>,
    client: Arc<Client>,
    slots: Arc<Semaphore>,
    /// One queue per peer, so a slow peer doesn't hold up the others.
    queues: Mutex<HashMap<i64, UnboundedSender<Arc<Outgoing>>>>,
}

impl Delivery {
    pub fn new(node: Arc<Node>, client: Arc<Client>) -> Self {
        Self {
            slots: Arc::new(Semaphore::new(node.config.max_concurrent_peers)),
            node,
            client,
            queues: Mutex::default(),
        }
    }

    pub fn send_to_all(&self, item: Outgoing) -> anyhow::Result<()> {
        let peers = self.node.db.peers()?;
        let item = Arc::new(item);
        let mut queues = self.queues.lock().unwrap_or_else(PoisonError::into_inner);
        // Dropping a removed peer's queue ends its task.
        queues.retain(|id, _| peers.iter().any(|peer| peer.id == *id));
        for peer in peers {
            let queue = queues.entry(peer.id).or_insert_with(|| {
                let (queue, items) = unbounded_channel();
                tokio::spawn(send_in_order(
                    peer.id,
                    items,
                    self.node.clone(),
                    self.client.clone(),
                    self.slots.clone(),
                ));
                queue
            });
            let _ = queue.send(item.clone());
        }
        Ok(())
    }
}

async fn send_in_order(
    peer: i64,
    mut items: UnboundedReceiver<Arc<Outgoing>>,
    node: Arc<Node>,
    client: Arc<Client>,
    slots: Arc<Semaphore>,
) {
    while let Some(item) = items.recv().await {
        let _slot = slots.acquire().await;
        // Read again for every item: its address, name or settings may have changed.
        let peer = match node.db.peer(peer) {
            Ok(Some(peer)) => peer,
            Ok(None) => return,
            Err(error) => {
                tracing::error!("can't read the peer list: {error:#}");
                continue;
            }
        };
        let id = &item.offer.id;
        let name = &peer.name;
        match send(&client, &peer, &item).await {
            Ok(Answer::Accept) => tracing::info!("sent {id} to {name}"),
            Ok(Answer::AlreadyHave) => tracing::info!("{name} already has {id}"),
            Ok(Answer::Deny { reason }) => tracing::info!("{name} declined {id}: {reason}"),
            Ok(Answer::TooLarge { limit }) => {
                tracing::info!("{id} is over the size limit of {name} ({limit} bytes)");
            }
            Ok(Answer::Unsupported) => tracing::info!("{name} can't use this kind of item: {id}"),
            Err(error) => tracing::warn!("did not send {id} to {name}: {error}"),
        }
    }
}

/// Offers an item and sends its content if the peer accepts.
async fn send(
    client: &Client,
    peer: &crate::db::Peer,
    item: &Outgoing,
) -> Result<Answer, CallError> {
    let answer = client.offer(peer, &item.offer).await?;
    if answer == Answer::Accept {
        client
            .send_content(peer, &item.offer.id, item.content.clone())
            .await?;
    }
    Ok(answer)
}
