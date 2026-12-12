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

#[test]
fn migration_preserves_debt_at_each_level_without_billing_twice() -> Result<(), TooDeep> {
    let mut source = ServiceTree::<6>::EMPTY;
    let mut target = ServiceTree::<6>::EMPTY;
    let root = world(0);
    let branch = world(1);
    let other = world(2);
    let moving = world(3);
    let neighbor = world(4);
    let child = world(5);
    let peers = Path::ROOT.child(root)?;
    let leaves = peers.child(branch)?;
    let children = leaves.child(moving)?;

    source.activate(other, &peers);
    source.activate(moving, &leaves);
    source.activate(neighbor, &leaves);
    source.activate(child, &children);
    source.charge(moving, &leaves, 12);
    assert!(source.take_debt(moving, &leaves).is_none());
    source.deactivate(child);
    source.deactivate(neighbor);
    source.deactivate(moving);
    let Some(debt) = source.take_debt(moving, &leaves) else {
        panic!("the source had outstanding debt");
    };
    assert!(source.take_debt(moving, &leaves).is_none());

    let mut spare = ServiceTree::<6>::EMPTY;
    spare.activate(moving, &leaves);
    spare.merge_debt(debt);
    spare.charge(moving, &leaves, 1);
    spare.deactivate(moving);
    let Some(debt) = spare.take_debt(moving, &leaves) else {
        panic!("running unopposed cannot settle debt");
    };
    assert_eq!(spare.consumed(root), 1);

    target.activate(other, &peers);
    target.charge(other, &peers, 64);
    target.activate(neighbor, &leaves);
    target.activate(child, &children);
    target.activate(moving, &leaves);
    target.merge_debt(debt);

    assert_eq!(target.consumed(root), 64);
    assert_eq!(target.consumed(moving), 0);
    assert_eq!(source.consumed(root), 12);
    source.activate(moving, &leaves);
    assert_eq!(
        source.next(),
        Some(moving),
        "the source transferred its debt"
    );
    assert_eq!(target.next(), Some(other), "the subtree owed the root peer");
    target.charge(other, &peers, 13);
    assert_eq!(
        target.next(),
        Some(neighbor),
        "the moving branch owed its peer"
    );
    target.charge(neighbor, &leaves, 13);
    target.charge(other, &peers, 13);
    assert_eq!(target.next(), Some(child), "local work owed its child");

    target.deactivate(child);
    target.deactivate(moving);
    let fresh = NodeRef {
        generation: 2,
        ..moving
    };
    target.activate(fresh, &leaves);
    assert_eq!(
        target.next(),
        Some(fresh),
        "a new generation cannot inherit migration debt"
    );
    source.charge(moving, &leaves, 12);
    source.deactivate(moving);
    let Some(ancestor_debt) = source.take_debt(fresh, &leaves) else {
        panic!("a new child still belongs to its parent's subtree");
    };
    target.merge_debt(ancestor_debt);
    assert_eq!(target.next(), Some(other));
    target.charge(other, &peers, 12);
    assert_eq!(target.next(), Some(fresh));
    Ok(())
}
