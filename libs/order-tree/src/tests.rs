use super::*;
use eevdf::{BASE_WEIGHT, Entity, Pick};

// Virtual units in one unit of slice at the base weight.
const GRAIN: u64 = 1024;
const MAX_SLICE: u64 = 8;

fn before(first: u64, second: u64) -> bool {
    let difference = first.wrapping_sub(second);
    difference != 1 << 63 && (difference as i64) < 0
}

struct Run;

impl Augment for Run {
    type Key = (u64, u64);
    type Summary = u64;
    type Query = u64;

    fn less(a: (u64, u64), b: (u64, u64)) -> bool {
        before(a.0, b.0) || (a.0 == b.0 && a.1 < b.1)
    }

    fn combine(a: u64, b: u64) -> u64 {
        if before(b, a) { b } else { a }
    }

    fn holds(average: u64, vruntime: u64) -> bool {
        average.wrapping_sub(vruntime) as i64 >= 0
    }
}

struct Records(Vec<Node<usize, (u64, u64), u64>>);

impl Store<usize, Run> for Records {
    fn node(&self, id: usize) -> Node<usize, (u64, u64), u64> {
        self.0[id]
    }

    fn set(&mut self, id: usize, node: Node<usize, (u64, u64), u64>) {
        self.0[id] = node;
    }

    fn same(a: usize, b: usize) -> bool {
        a == b
    }
}

// The height and summary of the subtree at `at`, after checking its shape all the way down.
fn checked(records: &Records, at: Option<usize>, nodes: &mut usize) -> (u8, Option<u64>) {
    let Some(id) = at else {
        return (0, None);
    };
    *nodes += 1;
    assert!(*nodes <= records.0.len(), "the links form a cycle");
    let node = records.0[id];
    let (left_height, left_summary) = checked(records, node.left, nodes);
    let (right_height, right_summary) = checked(records, node.right, nodes);
    assert_eq!(node.height, left_height.max(right_height) + 1);
    assert!(left_height.abs_diff(right_height) <= 1);
    let with_left = left_summary.map_or(node.own, |summary| Run::combine(summary, node.own));
    let summary = right_summary.map_or(with_left, |summary| Run::combine(with_left, summary));
    assert_eq!(node.summary, summary);
    (node.height, Some(summary))
}

#[test]
fn the_tree_picks_what_the_linear_pick_picks_and_walks_its_keys_in_order() {
    let mut random = 0x9e37_79b9_7f4a_7c15_u64;
    let mut draw = move |below: u64| {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        random % below
    };
    let capacity = 64;
    let empty = Node {
        left: None,
        right: None,
        height: 0,
        key: (0, 0),
        own: 0,
        summary: 0,
    };
    let mut records = Records(vec![empty; capacity]);
    let mut queued: Vec<Option<(u64, Entity)>> = vec![None; capacity];
    let mut tree = Tree::EMPTY;
    let mut sequence = 0;
    // Deadlines start just below the top of the ring, so keys wrap through zero. Every time is a
    // whole number of grains, so deadlines tie often.
    let mut average = u64::MAX - 40 * MAX_SLICE * GRAIN + 1;
    for _ in 0..20_000 {
        let id = draw(capacity as u64) as usize;
        if queued[id].is_some() {
            assert!(!tree.insert::<Run, Records>(&mut records, id));
            assert!(tree.remove::<Run, Records>(&mut records, id));
            assert_eq!(records.0[id].height, 0);
            queued[id] = None;
        } else {
            let slice = 1 + draw(MAX_SLICE);
            let lag = draw(2 * MAX_SLICE + 1) as i64 - MAX_SLICE as i64;
            let mut entity = Entity::new(BASE_WEIGHT);
            entity.place(average, lag * GRAIN as i64, slice);
            let deadline = entity.vruntime().wrapping_add(slice * GRAIN);
            records.0[id].key = (deadline, sequence);
            records.0[id].own = entity.vruntime();
            queued[id] = Some((sequence, entity));
            sequence += 1;
            assert!(tree.insert::<Run, Records>(&mut records, id));
        }
        average = average.wrapping_add(draw(3) * GRAIN);

        let mut nodes = 0;
        checked(&records, tree.root, &mut nodes);

        let mut arrivals: Vec<(u64, usize, Entity)> = (0..capacity)
            .filter_map(|id| queued[id].map(|(arrival, entity)| (arrival, id, entity)))
            .collect();
        assert_eq!(nodes, arrivals.len());
        arrivals.sort_unstable_by_key(|&(arrival, _, _)| arrival);
        let query = average
            .wrapping_add(draw(2 * MAX_SLICE + 1) * GRAIN)
            .wrapping_sub(MAX_SLICE * GRAIN);
        let mut pick = Pick::new(query);
        let mut expected = None;
        for &(_, id, entity) in &arrivals {
            if pick.offer(&entity) {
                expected = Some(id);
            }
        }
        assert_eq!(tree.pick::<Run, Records>(&records, query), expected);

        let mut by_key: Vec<usize> = arrivals.iter().map(|&(_, id, _)| id).collect();
        by_key.sort_by(|&a, &b| {
            if Run::less(records.0[a].key, records.0[b].key) {
                core::cmp::Ordering::Less
            } else {
                core::cmp::Ordering::Greater
            }
        });
        let mut walked = Vec::new();
        let mut at = tree.first();
        while let Some(id) = at {
            walked.push(id);
            assert!(walked.len() <= capacity, "the walk does not end");
            at = tree.next::<Run, Records>(&records, id);
        }
        assert_eq!(walked, by_key);
    }
}
