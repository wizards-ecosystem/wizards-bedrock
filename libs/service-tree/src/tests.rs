use super::ServiceTree;
use world_tree::{NodeRef, Path, TooDeep};

fn world(node: u32) -> NodeRef {
    NodeRef {
        node,
        generation: 1,
    }
}

#[test]
fn splitting_and_reopening_queues_cannot_multiply_a_parents_service() -> Result<(), TooDeep> {
    let mut tree = ServiceTree::<68>::EMPTY;
    let peers = Path::ROOT.child(world(0))?;
    let leaves = peers.child(world(1))?;
    let other = world(2);
    tree.activate(other, &peers);
    tree.activate(world(1), &peers);
    for id in 3..67 {
        tree.activate(world(id), &leaves);
    }

    let mut service = [0_u64; 67];
    for turn in 0..20_000 {
        let Some(selected) = tree.next() else {
            panic!("work disappeared from the service tree");
        };
        let index = selected.node as usize;
        let path = if index < 3 { &peers } else { &leaves };
        let cost = if index == 2 { 1 } else { 1 + turn % 16 };
        if turn % 3 == 0 {
            tree.deactivate(selected);
        }
        tree.charge(selected, path, cost);
        service[index] += cost;
        tree.activate(selected, path);
        let branch = service[1] + service[3..].iter().sum::<u64>();
        assert!(
            branch.abs_diff(service[2]) <= 16,
            "subtree escaped one dispatch of lag"
        );
    }
    assert!(
        service[1..].iter().all(|&ran| ran > 0),
        "a local queue starved"
    );

    assert_eq!(
        tree.consumed(world(1)),
        service[1] + service[3..].iter().sum::<u64>()
    );
    let total = service.iter().sum::<u64>();
    assert_eq!(tree.consumed(world(0)), total);
    for id in 1..67 {
        tree.deactivate(world(id));
    }
    assert_eq!(
        tree.next(),
        None,
        "the last departure left a runnable branch"
    );
    let fresh = NodeRef {
        generation: 2,
        ..other
    };
    tree.activate(fresh, &peers);
    tree.deactivate(other);
    assert_eq!(tree.consumed(fresh), 0);
    assert_eq!(tree.consumed(other), 0);
    tree.charge(fresh, &peers, 0);
    assert_eq!(tree.consumed(fresh), 0);
    assert_eq!(tree.consumed(world(0)), total);
    assert_eq!(
        tree.next(),
        Some(fresh),
        "a stale cancellation detached a new owner"
    );
    Ok(())
}
