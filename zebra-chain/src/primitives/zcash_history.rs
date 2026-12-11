//! Contains code that interfaces with the zcash_history crate from
//! librustzcash.

// TODO: remove after this module gets to be used
#![allow(missing_docs)]

mod tests;

use std::{collections::BTreeMap, io, sync::Arc};

use serde_big_array::BigArray;
pub use zcash_history::{V1, V2, V3};

use crate::{
    block::{Block, ChainHistoryMmrRootHash},
    orchard,
    parameters::{Network, NetworkUpgrade},
    sapling,
    work::difficulty::U256,
};

/// The note commitment tree roots of a block, used to construct its chain-history leaf.
///
/// The roots are grouped in a named struct rather than passed as adjacent positional arguments so
/// the Orchard and Ironwood roots — which reuse the same [`orchard::tree::Root`] type — cannot be
/// silently swapped, which would corrupt the ZIP-221 chain-history commitment.
#[derive(Clone, Copy)]
pub struct BlockCommitmentTreeRoots<'a> {
    /// The root of the block's Sapling note commitment tree.
    pub sapling: &'a sapling::tree::Root,
    /// The root of the block's Orchard note commitment tree.
    pub orchard: &'a orchard::tree::Root,
    /// The root of the block's Ironwood note commitment tree.
    pub ironwood: &'a orchard::tree::Root,
}

/// A trait to represent a version of `Tree`.
pub trait Version: zcash_history::Version {
    /// Convert a Block into the NodeData for this version.
    ///
    /// The Ironwood root in `roots` is ignored by all versions before V3 (NU6.3).
    fn block_to_history_node(
        block: Arc<Block>,
        network: &Network,
        roots: BlockCommitmentTreeRoots,
    ) -> Self::NodeData;
}

/// A MMR Tree using zcash_history::Tree.
///
/// Currently it should not be used as a long-term data structure because it
/// may grow without limits.
pub struct Tree<V: zcash_history::Version> {
    network: Network,
    network_upgrade: NetworkUpgrade,
    inner: zcash_history::Tree<V>,
}

/// An encoded tree node data.
pub struct NodeData {
    inner: [u8; zcash_history::MAX_NODE_DATA_SIZE],
}

impl From<&zcash_history::NodeData> for NodeData {
    /// Convert from librustzcash.
    fn from(inner_node: &zcash_history::NodeData) -> Self {
        let mut node = NodeData {
            inner: [0; zcash_history::MAX_NODE_DATA_SIZE],
        };
        inner_node
            .write(&mut &mut node.inner[..])
            .expect("buffer has the proper size");
        node
    }
}

/// An encoded entry in the tree.
///
/// Contains the node data and information about its position in the tree.
#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct Entry {
    #[serde(with = "BigArray")]
    inner: [u8; zcash_history::MAX_ENTRY_SIZE],
}

impl Entry {
    /// Reconstructs an [`Entry`] from raw serialized bytes written by an earlier database
    /// format, zero-padding (or truncating) to the current [`zcash_history::MAX_ENTRY_SIZE`].
    ///
    /// The on-disk width of an entry is `zcash_history::MAX_ENTRY_SIZE`, which grew when NU6.3
    /// (Ironwood) added fields to `zcash_history::NodeData`. Earlier formats stored the same node
    /// data in a narrower array with fewer trailing zero bytes, so copying the stored prefix into
    /// a zeroed current-width array preserves the entry. This is only used by the finalized
    /// state's backward-compatible history-tree deserialization; new entries are written at the
    /// current width.
    pub fn from_raw_bytes_padded(bytes: &[u8]) -> Self {
        let mut inner = [0; zcash_history::MAX_ENTRY_SIZE];
        let len = bytes.len().min(inner.len());
        inner[..len].copy_from_slice(&bytes[..len]);
        Entry { inner }
    }

    /// Create a leaf Entry for the given block, its network, and the roots of its
    /// note commitment trees.
    fn new_leaf<V: Version>(
        block: Arc<Block>,
        network: &Network,
        roots: BlockCommitmentTreeRoots,
    ) -> Self {
        let node_data = V::block_to_history_node(block, network, roots);
        let inner_entry = zcash_history::Entry::<V>::new_leaf(node_data);
        let mut entry = Entry {
            inner: [0; zcash_history::MAX_ENTRY_SIZE],
        };
        inner_entry
            .write(&mut &mut entry.inner[..])
            .expect("buffer has the proper size");
        entry
    }

    pub fn inner(&self) -> &[u8] {
        &self.inner
    }
}

impl From<&Vec<u8>> for Entry {
    /// Convert from a vector.
    fn from(inner: &Vec<u8>) -> Self {
        let mut node = Entry {
            inner: [0; zcash_history::MAX_ENTRY_SIZE],
        };
        node.inner[..inner.len()].copy_from_slice(inner);
        node
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct HistoryNodeIndex {
    pub upgrade: NetworkUpgrade,
    pub index: u32,
}

impl<V: Version> Tree<V>
where
    V::NodeData: Clone,
{
    /// Create a MMR tree with the given length from the given cache of nodes.
    ///
    /// The `peaks` are the peaks of the MMR tree to build and their position in the
    /// array representation of the tree.
    /// The `extra` are extra nodes that enable removing nodes from the tree, and their position.
    ///
    /// Note that the length is usually larger than the length of `peaks` and `extra`, since
    /// you don't need to pass every node, just the peaks of the tree (plus extra).
    ///
    /// # Panics
    ///
    /// Will panic if `peaks` is empty.
    #[allow(clippy::unwrap_in_result)]
    pub fn new_from_cache(
        network: &Network,
        network_upgrade: NetworkUpgrade,
        length: u32,
        peaks: &BTreeMap<u32, Entry>,
        extra: &BTreeMap<u32, Entry>,
    ) -> Result<Self, io::Error> {
        let branch_id = network_upgrade
            .branch_id()
            .expect("unexpected pre-Overwinter MMR history tree");
        let mut peaks_vec = Vec::new();
        for (idx, entry) in peaks {
            let inner_entry = zcash_history::Entry::from_bytes(branch_id.into(), entry.inner)?;
            peaks_vec.push((*idx, inner_entry));
        }
        let mut extra_vec = Vec::new();
        for (idx, entry) in extra {
            let inner_entry = zcash_history::Entry::from_bytes(branch_id.into(), entry.inner)?;
            extra_vec.push((*idx, inner_entry));
        }
        let inner = zcash_history::Tree::new(length, peaks_vec, extra_vec);
        Ok(Tree {
            network: network.clone(),
            network_upgrade,
            inner,
        })
    }

    /// Create a single-node MMR tree for the given block.
    ///
    /// The Ironwood root in `roots` is ignored for V1/V2 trees.
    #[allow(clippy::unwrap_in_result)]
    pub fn new_from_block(
        network: &Network,
        block: Arc<Block>,
        roots: BlockCommitmentTreeRoots,
    ) -> Result<(Self, Entry), io::Error> {
        let height = block
            .coinbase_height()
            .expect("block must have coinbase height during contextual verification");
        let network_upgrade = NetworkUpgrade::current(network, height);
        let entry0 = Entry::new_leaf::<V>(block, network, roots);
        let mut peaks = BTreeMap::new();
        peaks.insert(0u32, entry0);
        Ok((
            Tree::new_from_cache(network, network_upgrade, 1, &peaks, &BTreeMap::new())?,
            peaks
                .remove(&0u32)
                .expect("must work since it was just added"),
        ))
    }

    /// Append a new block to the tree, as a new leaf.
    ///
    /// The Ironwood root in `roots` is ignored for V1/V2 trees.
    ///
    /// Returns a vector of nodes added to the tree (leaf + internal nodes).
    ///
    /// # Panics
    ///
    /// Panics if the network upgrade of the given block is different from
    /// the network upgrade of the other blocks in the tree.
    #[allow(clippy::unwrap_in_result)]
    pub fn append_leaf(
        &mut self,
        block: Arc<Block>,
        roots: BlockCommitmentTreeRoots,
    ) -> Result<Vec<Entry>, zcash_history::Error> {
        let height = block
            .coinbase_height()
            .expect("block must have coinbase height during contextual verification");
        let network_upgrade = NetworkUpgrade::current(&self.network, height);

        assert!(
            network_upgrade == self.network_upgrade,
            "added block from network upgrade {:?} but history tree is restricted to {:?}",
            network_upgrade,
            self.network_upgrade
        );

        let node_data = V::block_to_history_node(block, &self.network, roots);
        let appended = self.inner.append_leaf(node_data)?;

        let mut new_nodes = Vec::new();
        for entry_link in appended {
            let mut entry = Entry {
                inner: [0; zcash_history::MAX_ENTRY_SIZE],
            };
            self.inner
                .resolve_link(entry_link)
                .expect("entry was just generated so it must be valid")
                .node()
                .write(&mut &mut entry.inner[..])
                .expect("buffer was created with enough capacity");
            new_nodes.push(entry);
        }
        Ok(new_nodes)
    }

    /// Return the root node of the tree.
    pub fn root_node_data(&self) -> V::NodeData {
        self.inner
            .root_node()
            .expect("must have root node")
            .data()
            .clone()
    }

    /// Return the root hash of the tree, i.e. `hashChainHistoryRoot`.
    pub fn hash(&self) -> ChainHistoryMmrRootHash {
        // Both append_leaf() and truncate_leaf() leave a root node, so it should
        // always exist.
        V::hash(&self.root_node_data()).into()
    }
}

impl<V: zcash_history::Version> std::fmt::Debug for Tree<V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tree")
            .field("network", &self.network)
            .field("network_upgrade", &self.network_upgrade)
            .finish()
    }
}

impl Version for zcash_history::V1 {
    /// Convert a Block into a V1::NodeData used in the MMR tree.
    ///
    /// Only the Sapling root in `roots` is used; the Orchard and Ironwood roots are ignored.
    fn block_to_history_node(
        block: Arc<Block>,
        network: &Network,
        roots: BlockCommitmentTreeRoots,
    ) -> Self::NodeData {
        let sapling_root = roots.sapling;
        let height = block
            .coinbase_height()
            .expect("block must have coinbase height during contextual verification");
        let network_upgrade = NetworkUpgrade::current(network, height);
        let branch_id = network_upgrade
            .branch_id()
            .expect("must have branch ID for chain history network upgrades");
        let block_hash = block.hash().0;
        let time: u32 = block
            .header
            .time
            .timestamp()
            .try_into()
            .expect("deserialized and generated timestamps are u32 values");
        let target = block.header.difficulty_threshold.0;
        let sapling_root: [u8; 32] = sapling_root.into();
        let work = block
            .header
            .difficulty_threshold
            .to_work()
            .expect("work must be valid during contextual verification");
        // There is no direct `std::primitive::u128` to `bigint::U256` conversion
        let work = primitive_types::U256::from_big_endian(&work.as_u128().to_be_bytes());

        let sapling_tx_count = block.sapling_transactions_count();

        match network_upgrade {
            NetworkUpgrade::Genesis
            | NetworkUpgrade::BeforeOverwinter
            | NetworkUpgrade::Overwinter
            | NetworkUpgrade::Sapling
            | NetworkUpgrade::Blossom => {
                panic!("HistoryTree does not exist for pre-Heartwood upgrades")
            }
            // Nu5 is included because this function is called by the V2 implementation
            // since the V1::NodeData is included inside the V2::NodeData.
            NetworkUpgrade::Heartwood
            | NetworkUpgrade::Canopy
            | NetworkUpgrade::Nu5
            | NetworkUpgrade::Nu6
            | NetworkUpgrade::Nu6_1
            | NetworkUpgrade::Nu6_2
            | NetworkUpgrade::Nu6_3
            | NetworkUpgrade::Nu7
            | NetworkUpgrade::Nu8 => {}
            #[cfg(zcash_unstable = "zfuture")]
            NetworkUpgrade::ZFuture => {}
        };

        zcash_history::NodeData {
            consensus_branch_id: branch_id.into(),
            subtree_commitment: block_hash,
            start_time: time,
            end_time: time,
            start_target: target,
            end_target: target,
            start_sapling_root: sapling_root,
            end_sapling_root: sapling_root,
            subtree_total_work: work,
            start_height: height.0 as u64,
            end_height: height.0 as u64,
            sapling_tx: sapling_tx_count,
        }
    }
}

impl Version for V2 {
    /// Convert a Block into a V2::NodeData used in the MMR tree.
    ///
    /// The Sapling and Orchard roots in `roots` are used; the Ironwood root is ignored.
    fn block_to_history_node(
        block: Arc<Block>,
        network: &Network,
        roots: BlockCommitmentTreeRoots,
    ) -> Self::NodeData {
        let orchard_tx_count = block.orchard_transactions_count();
        let node_data_v1 = V1::block_to_history_node(block, network, roots);
        let orchard_root: [u8; 32] = roots.orchard.into();
        Self::NodeData {
            v1: node_data_v1,
            start_orchard_root: orchard_root,
            end_orchard_root: orchard_root,
            orchard_tx: orchard_tx_count,
        }
    }
}

impl Version for V3 {
    /// Convert a Block into a V3::NodeData used in the MMR tree (NU6.3 onward).
    ///
    /// Extends the V2 node data with the Ironwood note commitment tree root and the count of
    /// transactions containing an Ironwood bundle.
    fn block_to_history_node(
        block: Arc<Block>,
        network: &Network,
        roots: BlockCommitmentTreeRoots,
    ) -> Self::NodeData {
        let ironwood_tx_count = block.ironwood_transactions_count();
        let node_data_v2 = V2::block_to_history_node(block, network, roots);
        let ironwood_root: [u8; 32] = roots.ironwood.into();
        Self::NodeData {
            v2: node_data_v2,
            start_ironwood_root: ironwood_root,
            end_ironwood_root: ironwood_root,
            ironwood_tx: ironwood_tx_count,
        }
    }
}

/// The inner data of a node in the history tree.
pub enum HistoryNodeData {
    /// A pre-Orchard node.
    PreOrchard(<zcash_history::V1 as zcash_history::Version>::NodeData),
    /// An Orchard-onward node (NU5 to pre-NU6.3).
    OrchardOnward(<zcash_history::V2 as zcash_history::Version>::NodeData),
    /// An Ironwood-onward node (NU6.3 onward).
    IronwoodOnward(<zcash_history::V3 as zcash_history::Version>::NodeData),
}

pub trait ExtractNodeData: zcash_history::Version {
    fn node_data_from_entry(
        network: &Network,
        network_upgrade: NetworkUpgrade,
        entry: &Entry,
    ) -> <Self as zcash_history::Version>::NodeData;

    fn wrap(data: <Self as zcash_history::Version>::NodeData) -> HistoryNodeData;
}

impl ExtractNodeData for V1 {
    fn node_data_from_entry(
        network: &Network,
        network_upgrade: NetworkUpgrade,
        entry: &Entry,
    ) -> <V1 as zcash_history::Version>::NodeData {
        Tree::<V1>::new_from_cache(
            network,
            network_upgrade,
            1,
            &BTreeMap::from([(0u32, entry.clone())]),
            &BTreeMap::new(),
        )
        .expect("peaks is not empty")
        .root_node_data()
    }

    fn wrap(data: <V1 as zcash_history::Version>::NodeData) -> HistoryNodeData {
        HistoryNodeData::PreOrchard(data)
    }
}

impl ExtractNodeData for V2 {
    fn node_data_from_entry(
        network: &Network,
        network_upgrade: NetworkUpgrade,
        entry: &Entry,
    ) -> <V2 as zcash_history::Version>::NodeData {
        Tree::<V2>::new_from_cache(
            network,
            network_upgrade,
            1,
            &BTreeMap::from([(0u32, entry.clone())]),
            &BTreeMap::new(),
        )
        .expect("peaks is not empty")
        .root_node_data()
    }

    fn wrap(data: <V2 as zcash_history::Version>::NodeData) -> HistoryNodeData {
        HistoryNodeData::OrchardOnward(data)
    }
}

impl ExtractNodeData for V3 {
    fn node_data_from_entry(
        network: &Network,
        network_upgrade: NetworkUpgrade,
        entry: &Entry,
    ) -> <V3 as zcash_history::Version>::NodeData {
        Tree::<V3>::new_from_cache(
            network,
            network_upgrade,
            1,
            &BTreeMap::from([(0u32, entry.clone())]),
            &BTreeMap::new(),
        )
        .expect("peaks is not empty")
        .root_node_data()
    }

    fn wrap(data: <V3 as zcash_history::Version>::NodeData) -> HistoryNodeData {
        HistoryNodeData::IronwoodOnward(data)
    }
}

impl HistoryNodeData {
    /// Convert an Entry into HistoryNodeData.
    ///
    /// Returns None if the network upgrade has no activation height,
    /// or if the network upgrade is before Heartwood.
    pub fn from_entry(
        network: &Network,
        entry: &Entry,
        network_upgrade: NetworkUpgrade,
    ) -> Option<Self> {
        // TODO: for now the Entry is used to create a temporary tree from which the inner data
        // can be taken. When zcash_history is updated, remove workaround and get the node data directly
        network_upgrade.activation_height(network)?;
        match network_upgrade {
            NetworkUpgrade::Genesis
            | NetworkUpgrade::BeforeOverwinter
            | NetworkUpgrade::Overwinter
            | NetworkUpgrade::Sapling
            | NetworkUpgrade::Blossom => None,

            NetworkUpgrade::Heartwood | NetworkUpgrade::Canopy => {
                let data = V1::node_data_from_entry(network, network_upgrade, entry);
                Some(V1::wrap(data))
            }

            NetworkUpgrade::Nu5
            | NetworkUpgrade::Nu6
            | NetworkUpgrade::Nu6_1
            | NetworkUpgrade::Nu6_2 => {
                let data = V2::node_data_from_entry(network, network_upgrade, entry);
                Some(V2::wrap(data))
            }

            NetworkUpgrade::Nu6_3 | NetworkUpgrade::Nu7 | NetworkUpgrade::Nu8 => {
                let data = V3::node_data_from_entry(network, network_upgrade, entry);
                Some(V3::wrap(data))
            }

            #[cfg(zcash_unstable = "zfuture")]
            NetworkUpgrade::ZFuture => {
                let data = V3::node_data_from_entry(network, network_upgrade, entry);
                Some(V3::wrap(data))
            }
        }
    }

    /// Return the consensus branch id of this history node.
    pub fn subtree_commitment(&self) -> [u8; 32] {
        match self {
            HistoryNodeData::PreOrchard(v1) => v1.subtree_commitment,
            HistoryNodeData::OrchardOnward(v2) => v2.v1.subtree_commitment,
            HistoryNodeData::IronwoodOnward(v3) => v3.v2.v1.subtree_commitment,
        }
    }

    /// Return the consensus branch id of this history node.
    pub fn consensus_branch_id(&self) -> u32 {
        match self {
            HistoryNodeData::PreOrchard(v1) => v1.consensus_branch_id,
            HistoryNodeData::OrchardOnward(v2) => v2.v1.consensus_branch_id,
            HistoryNodeData::IronwoodOnward(v3) => v3.v2.v1.consensus_branch_id,
        }
    }

    /// Return the start height of this history node.
    pub fn start_height(&self) -> u64 {
        match self {
            HistoryNodeData::PreOrchard(v1) => v1.start_height,
            HistoryNodeData::OrchardOnward(v2) => v2.v1.start_height,
            HistoryNodeData::IronwoodOnward(v3) => v3.v2.v1.start_height,
        }
    }

    /// Return the end height of this history node.
    pub fn end_height(&self) -> u64 {
        match self {
            HistoryNodeData::PreOrchard(v1) => v1.end_height,
            HistoryNodeData::OrchardOnward(v2) => v2.v1.end_height,
            HistoryNodeData::IronwoodOnward(v3) => v3.v2.v1.end_height,
        }
    }

    /// Return the start target bits of this history node.
    pub fn start_target(&self) -> u32 {
        match self {
            HistoryNodeData::PreOrchard(v1) => v1.start_target,
            HistoryNodeData::OrchardOnward(v2) => v2.v1.start_target,
            HistoryNodeData::IronwoodOnward(v3) => v3.v2.v1.start_target,
        }
    }

    /// Return the end target bits of this history node.
    pub fn end_target(&self) -> u32 {
        match self {
            HistoryNodeData::PreOrchard(v1) => v1.end_target,
            HistoryNodeData::OrchardOnward(v2) => v2.v1.end_target,
            HistoryNodeData::IronwoodOnward(v3) => v3.v2.v1.end_target,
        }
    }

    /// Return the start time of this history node.
    pub fn start_time(&self) -> u32 {
        match self {
            HistoryNodeData::PreOrchard(v1) => v1.start_time,
            HistoryNodeData::OrchardOnward(v2) => v2.v1.start_time,
            HistoryNodeData::IronwoodOnward(v3) => v3.v2.v1.start_time,
        }
    }

    /// Return the end time of this history node.
    pub fn end_time(&self) -> u32 {
        match self {
            HistoryNodeData::PreOrchard(v1) => v1.end_time,
            HistoryNodeData::OrchardOnward(v2) => v2.v1.end_time,
            HistoryNodeData::IronwoodOnward(v3) => v3.v2.v1.end_time,
        }
    }

    /// Return the start sapling root of this history node.
    pub fn start_sapling_root(&self) -> [u8; 32] {
        match self {
            HistoryNodeData::PreOrchard(v1) => v1.start_sapling_root,
            HistoryNodeData::OrchardOnward(v2) => v2.v1.start_sapling_root,
            HistoryNodeData::IronwoodOnward(v3) => v3.v2.v1.start_sapling_root,
        }
    }

    /// Return the end sapling root of this history node.
    pub fn end_sapling_root(&self) -> [u8; 32] {
        match self {
            HistoryNodeData::PreOrchard(v1) => v1.end_sapling_root,
            HistoryNodeData::OrchardOnward(v2) => v2.v1.end_sapling_root,
            HistoryNodeData::IronwoodOnward(v3) => v3.v2.v1.end_sapling_root,
        }
    }

    /// Return the start orchard root of this history node.
    pub fn start_orchard_root(&self) -> [u8; 32] {
        match self {
            HistoryNodeData::PreOrchard(_) => [0u8; 32],
            HistoryNodeData::OrchardOnward(v2) => v2.start_orchard_root,
            HistoryNodeData::IronwoodOnward(v3) => v3.v2.start_orchard_root,
        }
    }

    /// Return the end orchard root of this history node.
    pub fn end_orchard_root(&self) -> [u8; 32] {
        match self {
            HistoryNodeData::PreOrchard(_) => [0u8; 32],
            HistoryNodeData::OrchardOnward(v2) => v2.end_orchard_root,
            HistoryNodeData::IronwoodOnward(v3) => v3.v2.end_orchard_root,
        }
    }

    /// Return the number of sapling transactions of this history node.
    pub fn sapling_tx(&self) -> u64 {
        match self {
            HistoryNodeData::PreOrchard(v1) => v1.sapling_tx,
            HistoryNodeData::OrchardOnward(v2) => v2.v1.sapling_tx,
            HistoryNodeData::IronwoodOnward(v3) => v3.v2.v1.sapling_tx,
        }
    }

    /// Return the number of orchard transactions of this history node.
    pub fn orchard_tx(&self) -> u64 {
        match self {
            HistoryNodeData::PreOrchard(_) => 0,
            HistoryNodeData::OrchardOnward(v2) => v2.orchard_tx,
            HistoryNodeData::IronwoodOnward(v3) => v3.v2.orchard_tx,
        }
    }

    /// Return the total work of this history node.
    pub fn subtree_total_work(&self) -> U256 {
        match self {
            HistoryNodeData::PreOrchard(v1) => U256(v1.subtree_total_work.0),
            HistoryNodeData::OrchardOnward(v2) => U256(v2.v1.subtree_total_work.0),
            HistoryNodeData::IronwoodOnward(v3) => U256(v3.v2.v1.subtree_total_work.0),
        }
    }

    /// Return the start ironwood root of this history node.
    pub fn start_ironwood_root(&self) -> [u8; 32] {
        match self {
            HistoryNodeData::PreOrchard(_) | HistoryNodeData::OrchardOnward(_) => [0u8; 32],
            HistoryNodeData::IronwoodOnward(v3) => v3.start_ironwood_root,
        }
    }

    /// Return the end ironwood root of this history node.
    pub fn end_ironwood_root(&self) -> [u8; 32] {
        match self {
            HistoryNodeData::PreOrchard(_) | HistoryNodeData::OrchardOnward(_) => [0u8; 32],
            HistoryNodeData::IronwoodOnward(v3) => v3.end_ironwood_root,
        }
    }

    /// Return the number of ironwood transactions of this history node.
    pub fn ironwood_tx(&self) -> u64 {
        match self {
            HistoryNodeData::PreOrchard(_) | HistoryNodeData::OrchardOnward(_) => 0,
            HistoryNodeData::IronwoodOnward(v3) => v3.ironwood_tx,
        }
    }
}
