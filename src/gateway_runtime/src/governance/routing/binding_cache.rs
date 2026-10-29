//! Exact instance-wide LRU. Nodes are contiguous, indices never escape the lock.
use crate::{Error, Result};
use hashbrown::HashTable;
use std::{collections::hash_map::RandomState, hash::BuildHasher, sync::Mutex, time::Instant};

const NONE: u32 = u32::MAX;
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BindingKey {
    pub tenant: u64,
    pub credential: u64,
    pub scope: u64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BindingHandle {
    pub target: u64,
    pub version: u64,
}
#[derive(Clone, Copy)]
struct Node {
    key: BindingKey,
    binding: BindingHandle,
    accessed_ns: u64,
    prev: u32,
    next: u32,
    hash: u64,
}
struct Inner {
    index: HashTable<u32>,
    nodes: Vec<Node>,
    capacity: usize,
    head: u32,
    tail: u32,
    hits: u64,
    misses: u64,
    evictions: u64,
}
#[derive(Debug, Clone, Copy, serde::Serialize)]
pub struct BindingCacheStatus {
    pub entries: usize,
    pub capacity: usize,
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    pub node_bytes: usize,
}
/// The mutex linearizes lookup, the real monotonic timestamp and exact recency.
/// No await, I/O, user code, String/Arc cloning or external node handles inside it.
pub struct BindingCache {
    hash: RandomState,
    epoch: Instant,
    inner: Mutex<Inner>,
}
impl BindingCache {
    pub fn new(capacity: usize) -> Result<Self> {
        if capacity == 0 || capacity >= u32::MAX as usize {
            return Err(Error::Config("invalid binding cache capacity".into()));
        }
        Ok(Self {
            hash: RandomState::new(),
            epoch: Instant::now(),
            inner: Mutex::new(Inner {
                index: HashTable::with_capacity(capacity.saturating_mul(2)),
                nodes: Vec::with_capacity(capacity),
                capacity,
                head: NONE,
                tail: NONE,
                hits: 0,
                misses: 0,
                evictions: 0,
            }),
        })
    }
    pub fn lookup_and_touch(&self, key: BindingKey) -> Result<Option<BindingHandle>> {
        let hash = self.hash.hash_one(key);
        let mut c = self
            .inner
            .lock()
            .map_err(|_| Error::Config("binding cache poisoned".into()))?;
        let node = c
            .index
            .find(hash, |i| c.nodes[*i as usize].key == key)
            .copied();
        let Some(i) = node else {
            c.misses += 1;
            return Ok(None);
        };
        c.hits += 1;
        c.nodes[i as usize].accessed_ns =
            self.epoch.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64;
        c.promote(i);
        Ok(Some(c.nodes[i as usize].binding))
    }
    /// Publication is not a request access: preserve recency for an existing node.
    /// The request subsequently performs its own lookup_and_touch, including waiters.
    #[cfg(all(test, feature = "protocol-openai"))]
    pub(crate) fn publish(&self, key: BindingKey, binding: BindingHandle) -> Result<()> {
        self.publish_inner(key, binding, false)
    }
    pub(crate) fn publish_and_touch(&self, key: BindingKey, binding: BindingHandle) -> Result<()> {
        self.publish_inner(key, binding, true)
    }
    fn publish_inner(&self, key: BindingKey, binding: BindingHandle, touch: bool) -> Result<()> {
        let hash = self.hash.hash_one(key);
        let mut c = self
            .inner
            .lock()
            .map_err(|_| Error::Config("binding cache poisoned".into()))?;
        if let Some(i) = c
            .index
            .find(hash, |i| c.nodes[*i as usize].key == key)
            .copied()
        {
            if c.nodes[i as usize].binding.version <= binding.version {
                c.nodes[i as usize].binding = binding;
            }
            if touch {
                c.nodes[i as usize].accessed_ns =
                    self.epoch.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64;
                c.promote(i);
            }
            return Ok(());
        }
        let i = if c.nodes.len() == c.capacity {
            let i = c.tail;
            let old_hash = c.nodes[i as usize].hash;
            c.index
                .find_entry(old_hash, |v| *v == i)
                .expect("LRU index")
                .remove();
            c.unlink(i);
            c.evictions += 1;
            i
        } else {
            let i = c.nodes.len() as u32;
            c.nodes.push(Node {
                key,
                binding,
                accessed_ns: 0,
                prev: NONE,
                next: NONE,
                hash,
            });
            i
        };
        c.nodes[i as usize] = Node {
            key,
            binding,
            accessed_ns: 0,
            prev: NONE,
            next: NONE,
            hash,
        };
        let Inner { index, nodes, .. } = &mut *c;
        index.insert_unique(hash, i, |v| nodes[*v as usize].hash);
        c.attach_head(i);
        if touch {
            c.nodes[i as usize].accessed_ns =
                self.epoch.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64;
        }
        Ok(())
    }
    pub fn status(&self) -> Result<BindingCacheStatus> {
        let c = self
            .inner
            .lock()
            .map_err(|_| Error::Config("binding cache poisoned".into()))?;
        Ok(BindingCacheStatus {
            entries: c.nodes.len(),
            capacity: c.capacity,
            hits: c.hits,
            misses: c.misses,
            evictions: c.evictions,
            node_bytes: std::mem::size_of::<Node>(),
        })
    }
    #[cfg(all(test, feature = "protocol-openai"))]
    pub(super) fn snapshot(&self) -> Vec<(BindingKey, u64)> {
        let c = self.inner.lock().unwrap();
        let mut result = Vec::new();
        let mut i = c.head;
        while i != NONE {
            let n = c.nodes[i as usize];
            result.push((n.key, n.accessed_ns));
            i = n.next;
        }
        result
    }
}
impl Inner {
    fn unlink(&mut self, i: u32) {
        let n = self.nodes[i as usize];
        if n.prev == NONE {
            self.head = n.next;
        } else {
            self.nodes[n.prev as usize].next = n.next;
        }
        if n.next == NONE {
            self.tail = n.prev;
        } else {
            self.nodes[n.next as usize].prev = n.prev;
        }
    }
    fn attach_head(&mut self, i: u32) {
        self.nodes[i as usize].prev = NONE;
        self.nodes[i as usize].next = self.head;
        if self.head != NONE {
            self.nodes[self.head as usize].prev = i;
        } else {
            self.tail = i;
        }
        self.head = i;
    }
    fn promote(&mut self, i: u32) {
        if self.head != i {
            self.unlink(i);
            self.attach_head(i);
        }
    }
}
