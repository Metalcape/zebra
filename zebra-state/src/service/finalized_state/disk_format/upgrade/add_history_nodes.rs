//! Handle adding history nodes for the latest network upgrade to the database.

use std::{collections::BTreeMap, sync::Arc};

use crossbeam_channel::{Receiver, TryRecvError};

use semver::Version;

use tap::tap::Tap;

use zebra_chain::{
    block::{Block, ChainHistoryBlockTxAuthCommitmentHash, Commitment, Height},
    history_tree::{HistoryTree, NonEmptyHistoryTree},
    parameters::{Network, NetworkUpgrade},
    primitives::zcash_history::{BlockCommitmentTreeRoots, HistoryNodeIndex},
    serialization::BytesInDisplayOrder,
};

use crate::{service::finalized_state::ZebraDb, HashOrHeight};

use super::{super::super::DiskWriteBatch, CancelFormatChange, DiskFormatUpgrade};

/// The number of block heights whose history nodes are written in each database batch.
const WRITE_BATCH_HEIGHTS: u32 = 10_000;

/// The number of evenly spaced heights checked for each network upgrade by
/// [`AddHistoryNodes::validate`], in addition to the activation height.
const VALIDATION_SAMPLES_PER_UPGRADE: u32 = 64;

/// Implements [`DiskFormatUpgrade`] for adding history tree nodes to the database.
pub struct AddHistoryNodes {
    version: Version,
}

impl AddHistoryNodes {
    pub fn new(major: u64, minor: u64, patch: u64) -> Self {
        Self {
            version: Version::new(major, minor, patch),
        }
    }
}

impl DiskFormatUpgrade for AddHistoryNodes {
    fn version(&self) -> Version {
        self.version.clone()
    }

    fn description(&self) -> &'static str {
        "add history nodes upgrade"
    }

    /// Runs disk format upgrade for adding history tree nodes to the database.
    ///
    /// The function creates a new history tree for each network upgrade, and
    /// pushes all finalized blocks to it, saving the generated nodes to the
    /// database in append order.
    ///
    /// Returns `Ok` if the upgrade completed, and `Err` if it was cancelled.
    #[allow(clippy::unwrap_in_result)]
    fn run(
        &self,
        initial_tip_height: Height,
        zebra_db: &ZebraDb,
        cancel_receiver: &Receiver<CancelFormatChange>,
    ) -> Result<(), CancelFormatChange> {
        info!("Running history node db upgrade");

        // Existing nodes are not cleared: blocks committed while this upgrade runs write their own
        // nodes above `initial_tip_height`, and clearing them would leave gaps. Nodes are
        // deterministic, so rewriting a node that already exists stores the same value.

        let history_tree = zebra_db.history_tree();

        if history_tree.is_none() {
            // If the history tree is empty, there is nothing to do
            return Ok(());
        }

        let network = zebra_db.network();
        let upgrades_with_history = upgrades_with_history(zebra_db);
        if upgrades_with_history.is_empty() {
            // There is nothing to do
            return Ok(());
        }

        // Iterate over all network upgrades with history nodes
        for (upgrade, activation_height_option) in upgrades_with_history.iter() {
            info!("Generating history nodes for {}", upgrade);

            // Return early if the upgrade is cancelled.
            if !matches!(cancel_receiver.try_recv(), Err(TryRecvError::Empty)) {
                return Err(CancelFormatChange);
            }

            // We reached a future upgrade, or the upgrade is not available
            if activation_height_option.is_none() {
                break;
            }

            let activation_height = activation_height_option.unwrap();

            // We reached the tip
            if initial_tip_height < activation_height {
                break;
            }

            let mut inner_tree: Option<NonEmptyHistoryTree> = None;

            // Read all blocks before the tip for this network upgrade from db, push them into a new
            // history tree, and store the returned nodes. Finally, write the nodes to the database.
            let last_block_height = upgrade
                .next_upgrade()
                .and_then(|u| u.activation_height(&network).map(|h| h - 1))
                .flatten()
                .unwrap_or(initial_tip_height)
                .min(initial_tip_height);

            let mut batch = DiskWriteBatch::new();
            let mut index = 0u32;
            for h in activation_height.0..=last_block_height.0 {
                // Return early if the upgrade is cancelled.
                if !matches!(cancel_receiver.try_recv(), Err(TryRecvError::Empty)) {
                    return Err(CancelFormatChange);
                }

                let height = Height(h);
                let block = zebra_db
                    .block(HashOrHeight::Height(height))
                    .expect("finalized blocks have complete primary data")
                    .expect("block at height between activation and tip must exist");
                let sapling_root = zebra_db
                    .sapling_tree_by_height(&height)
                    .expect("sapling tree at finalized height must exist")
                    .root();
                let orchard_root = zebra_db
                    .orchard_tree_by_height(&height)
                    .expect("orchard tree at finalized height must exist")
                    .root();
                let ironwood_root = zebra_db
                    .ironwood_tree_by_height(&height)
                    .expect("ironwood tree at finalized height must exist")
                    .root();
                let roots = BlockCommitmentTreeRoots {
                    sapling: &sapling_root,
                    orchard: &orchard_root,
                    ironwood: &ironwood_root,
                };

                let nodes = match inner_tree {
                    Some(ref mut t) => t.push(block, roots).expect(
                        "pushing already finalized block into new history tree should succeed",
                    ),
                    None => {
                        let tree = NonEmptyHistoryTree::from_block(&network, block, roots)
                            .expect("history tree should exist post-Heartwood");
                        let nodes = tree.peaks().values().cloned().collect::<Vec<_>>();
                        inner_tree = Some(tree);
                        nodes
                    }
                };

                nodes.iter().for_each(|node| {
                    batch.write_history_node(
                        zebra_db,
                        HistoryNodeIndex {
                            upgrade: *upgrade,
                            index,
                        },
                        node.clone(),
                    );
                    index += 1;
                });

                // Write the nodes in chunks of heights, so the batch doesn't hold every node of a
                // long network upgrade in memory.
                if (h - activation_height.0 + 1) % WRITE_BATCH_HEIGHTS == 0 {
                    zebra_db
                        .write_batch(std::mem::replace(&mut batch, DiskWriteBatch::new()))
                        .expect("unexpected database write failure");
                }
            }

            zebra_db
                .write_batch(batch)
                .expect("unexpected database write failure");
            info!("Added {} history nodes for upgrade {:?}", index, upgrade);
        }

        // This upgrade runs once per database, so check every height here. `validate` runs at
        // every startup and only checks a sample of heights.
        info!("Checking every history node written by the upgrade");
        check_history_nodes(zebra_db, cancel_receiver, HeightsToCheck::All)?
            .unwrap_or_else(|e| panic!("history nodes written by the upgrade are invalid: {e}"));

        Ok(())
    }

    /// Checks a sample of the stored history nodes against the block header commitments.
    ///
    /// This runs at every startup, so it only checks [`VALIDATION_SAMPLES_PER_UPGRADE`] heights
    /// for each network upgrade. [`AddHistoryNodes::run`] checks every height once, after
    /// writing the nodes.
    fn validate(
        &self,
        zebra_db: &ZebraDb,
        cancel_receiver: &Receiver<CancelFormatChange>,
    ) -> Result<Result<(), String>, CancelFormatChange> {
        info!("Checking history nodes database upgrade");

        check_history_nodes(
            zebra_db,
            cancel_receiver,
            HeightsToCheck::Sample(VALIDATION_SAMPLES_PER_UPGRADE),
        )
    }
}

/// The heights checked for each network upgrade by [`check_history_nodes`].
#[derive(Copy, Clone, Debug)]
enum HeightsToCheck {
    /// Every height from the activation height to the last height.
    All,

    /// This number of evenly spaced heights, plus the activation height.
    Sample(u32),
}

/// The number of checked heights between progress logs, when checking every height.
const CHECK_PROGRESS_INTERVAL: usize = 100_000;

/// Checks the stored history nodes against the block header commitments.
///
/// Each check rebuilds the history tree from the stored peaks at a height, and compares its root
/// with the commitment in the next block.
#[allow(clippy::unwrap_in_result)]
fn check_history_nodes(
    zebra_db: &ZebraDb,
    cancel_receiver: &Receiver<CancelFormatChange>,
    heights_to_check: HeightsToCheck,
) -> Result<Result<(), String>, CancelFormatChange> {
    let network = zebra_db.network().clone();
    let upgrades_with_history = upgrades_with_history(zebra_db);
    if upgrades_with_history.is_empty() {
        // There is nothing to do
        return Ok(Ok(()));
    }

    let Some(tip_height) = zebra_db.finalized_tip_height() else {
        if zebra_db.last_history_node_index().is_some() {
            return Ok(Err(
                "History nodes must not exist if there is no finalized block".to_owned(),
            ));
        }

        // There is nothing to do
        return Ok(Ok(()));
    };

    for (upgrade, activation_height_option) in upgrades_with_history.iter() {
        // We reached a future upgrade, or the upgrade is not available
        let Some(activation_height) = *activation_height_option else {
            break;
        };

        // We reached the tip
        if tip_height < activation_height {
            break;
        }

        let last_block_height = upgrade
            .next_upgrade()
            .and_then(|u| u.activation_height(&network).map(|h| h - 1))
            .flatten()
            .unwrap_or(tip_height)
            .min(tip_height);

        let heights: Box<dyn Iterator<Item = Height>> = match heights_to_check {
            HeightsToCheck::All => {
                Box::new((activation_height.0..=last_block_height.0).map(Height))
            }
            HeightsToCheck::Sample(samples) => {
                Box::new(sample_heights(activation_height, last_block_height, samples).into_iter())
            }
        };

        for (checked, height) in heights.enumerate() {
            // Return early if the upgrade is cancelled.
            if !matches!(cancel_receiver.try_recv(), Err(TryRecvError::Empty)) {
                return Err(CancelFormatChange);
            }

            if checked > 0 && checked % CHECK_PROGRESS_INTERVAL == 0 {
                info!(?height, %upgrade, "checked {checked} history node heights");
            }

            let history_tree =
                match tree_from_nodes(zebra_db, &network, *upgrade, activation_height, height) {
                    Ok(tree) => tree,
                    Err(e) => return Ok(Err(e)),
                };

            if let Err(e) = check_tree_at_height(zebra_db, &network, *upgrade, height, history_tree)
            {
                return Ok(Err(e));
            }
        }

        info!("Verified history nodes for {}", upgrade);
    }

    Ok(Ok(()))
}

/// Returns up to `samples + 1` heights spread evenly from `first` to `last`, both included.
fn sample_heights(first: Height, last: Height, samples: u32) -> Vec<Height> {
    let span = last.0.saturating_sub(first.0);
    let samples = samples.clamp(1, span.max(1));

    let mut heights: Vec<Height> = (0..=samples)
        .map(|i| {
            let offset = u64::from(span) * u64::from(i) / u64::from(samples);
            let offset =
                u32::try_from(offset).expect("offset is at most span, which is a u32 value");
            Height(first.0 + offset)
        })
        .collect();
    heights.dedup();

    heights
}

/// Rebuilds the history tree of `upgrade` at `height` from the peaks stored in the database.
///
/// Returns an error if a peak is missing.
#[allow(clippy::unwrap_in_result)]
fn tree_from_nodes(
    zebra_db: &ZebraDb,
    network: &Network,
    upgrade: NetworkUpgrade,
    activation_height: Height,
    height: Height,
) -> Result<HistoryTree, String> {
    let missing_node = |index| format!("missing history node {index} for {upgrade}");

    let activation_node = zebra_db
        .history_node(HistoryNodeIndex { upgrade, index: 0 })
        .ok_or_else(|| missing_node(0))?;
    let activation_tree: HistoryTree = NonEmptyHistoryTree::from_cache(
        network,
        1,
        BTreeMap::from([(0, activation_node)]),
        activation_height,
    )
    .map_err(|e| format!("invalid activation history node for {upgrade}: {e}"))?
    .into();

    let peak_ids = activation_tree
        .peaks_at(height)
        .expect("height is at or after the upgrade's activation height");
    let size = activation_tree
        .node_count_at(height)
        .expect("height is at or after the upgrade's activation height");

    let peaks = peak_ids
        .into_iter()
        .map(|index| {
            zebra_db
                .history_node(HistoryNodeIndex { upgrade, index })
                .map(|node| (index, node))
                .ok_or_else(|| missing_node(index))
        })
        .collect::<Result<BTreeMap<_, _>, _>>()?;

    NonEmptyHistoryTree::from_cache(network, size, peaks, height)
        .map(HistoryTree::from)
        .map_err(|e| format!("invalid history nodes for {upgrade} at height {height:?}: {e}"))
}

/// Checks the history tree rebuilt at `height` against the commitment in the next block.
///
/// If `height` is the finalized tip, there is no next block yet, so the tree is checked against
/// the history tree stored for the tip instead. If the tip moved while checking, the check is
/// skipped, because the next block is checked by the next validation.
#[allow(clippy::unwrap_in_result)]
fn check_tree_at_height(
    zebra_db: &ZebraDb,
    network: &Network,
    upgrade: NetworkUpgrade,
    height: Height,
    history_tree: HistoryTree,
) -> Result<(), String> {
    let next_height = (height + 1).expect("height is at or below the finalized tip");

    if let Some(next_block) = zebra_db
        .block(HashOrHeight::Height(next_height))
        .expect("finalized blocks have complete primary data")
    {
        return compare_hashes(network, upgrade, height, history_tree.into(), next_block);
    }

    let stored_tree = zebra_db.history_tree();
    match stored_tree.as_ref().as_ref() {
        Some(stored) if stored.current_height() == height => {
            if Some(stored.hash()) == history_tree.hash() {
                Ok(())
            } else {
                Err(format!(
                    "History tree hash mismatch for {upgrade} at the tip height {height:?}"
                ))
            }
        }
        _ => Ok(()),
    }
}

fn upgrades_with_history(db: &ZebraDb) -> Vec<(NetworkUpgrade, Option<Height>)> {
    let network = db.network();
    let tip_height = db.finalized_tip_height().unwrap_or(Height::MIN);
    let current_upgrade = NetworkUpgrade::current(&network, tip_height);

    // Return an empty Vec if the chaintip has not reached Heartwood yet.
    let is_before_heartwood = NetworkUpgrade::iter()
        .take_while(|u| *u != NetworkUpgrade::Heartwood)
        .any(|u| u == current_upgrade);
    if is_before_heartwood {
        return Vec::new();
    }

    let history_tree_upgrades: Vec<NetworkUpgrade> = NetworkUpgrade::iter()
        .skip_while(|u| *u != NetworkUpgrade::Heartwood)
        .take_while(|u| *u != current_upgrade)
        .chain(std::iter::once(current_upgrade))
        .collect();

    // Remove upgrades with the same activation heights by keeping only the last one
    // This can happen in tests and causes a confusing bug if not handled
    history_tree_upgrades
        .iter()
        .map(|upgrade| (*upgrade, upgrade.activation_height(&network)))
        .collect::<Vec<(_, _)>>()
        .tap_mut(|v| {
            v.dedup_by(|a, b| {
                a.1 == b.1 && {
                    *b = *a;
                    true
                }
            })
        })
}

fn get_hashes(
    network: &Network,
    history_tree: Arc<HistoryTree>,
    block: Arc<Block>,
) -> Result<([u8; 32], [u8; 32]), String> {
    let block_commitment = block.commitment(network);
    match block_commitment {
        Ok(Commitment::ChainHistoryRoot(root_hash)) => Ok((
            root_hash.bytes_in_display_order(),
            history_tree
                .hash()
                .expect("tree is not empty")
                .bytes_in_display_order(),
        )),
        Ok(Commitment::ChainHistoryBlockTxAuthCommitment(commitment)) => {
            let auth_data_root = block.auth_data_root();
            let tree_hash = history_tree.hash().expect("tree is not empty");
            let new_commitment = ChainHistoryBlockTxAuthCommitmentHash::from_commitments(
                &tree_hash,
                &auth_data_root,
            );

            Ok((
                commitment.bytes_in_display_order(),
                new_commitment.bytes_in_display_order(),
            ))
        }
        _ => Err("Unexpected commitment type".to_owned()),
    }
}

fn compare_hashes(
    network: &Network,
    upgrade: NetworkUpgrade,
    height: Height,
    history_tree: Arc<HistoryTree>,
    block: Arc<Block>,
) -> Result<(), String> {
    match get_hashes(network, history_tree, block) {
        Ok((expected_hash, new_hash)) => {
            // Compare the hashes
            if expected_hash != new_hash {
                Err(format!(
                    "History tree hash mismatch for {upgrade} with last block at height {height:?}\nExpected: {}\nCalculated: {}",
                    hex::encode(expected_hash),
                    hex::encode(new_hash),
                )
                .to_string())
            } else {
                Ok(())
            }
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_heights_includes_both_ends() {
        let _init_guard = zebra_test::init();

        assert_eq!(sample_heights(Height(5), Height(5), 64), vec![Height(5)]);
        assert_eq!(
            sample_heights(Height(5), Height(8), 64),
            vec![Height(5), Height(6), Height(7), Height(8)],
        );

        let heights = sample_heights(Height(1_000), Height(2_000_000), 64);
        assert_eq!(heights.len(), 65);
        assert_eq!(heights.first(), Some(&Height(1_000)));
        assert_eq!(heights.last(), Some(&Height(2_000_000)));
        assert!(heights.windows(2).all(|w| w[0] < w[1]));
    }
}
