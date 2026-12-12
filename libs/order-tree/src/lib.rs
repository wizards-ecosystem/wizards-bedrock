#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

pub mod proof;
#[cfg(test)]
mod tests;

#[cfg(verus_only)]
use vstd::prelude::*;
#[cfg(not(verus_only))]
use vstd::prelude::{Ghost, Set, nat};
use vstd::prelude::{verus, verus_spec, verus_verify};

#[verus_verify]
#[derive(Copy, Debug)]
pub struct Node<Id, K, S> {
    pub left: Option<Id>,
    pub right: Option<Id>,
    pub height: u8,
    pub key: K,
    pub own: S,
    pub summary: S,
}

#[verus_verify]
impl<Id: Copy, K: Copy, S: Copy> Clone for Node<Id, K, S> {
    #[verus_spec(out => ensures out == *self,)]
    fn clone(&self) -> Self {
        *self
    }
}

// The keys a subtree's keys lie strictly between, if any.
type Bounds<K> = (Option<K>, Option<K>);

#[verus_verify]
#[derive(Copy, Debug)]
pub struct Tree<Id> {
    root: Option<Id>,
    first: Option<Id>,
}

#[verus_verify]
impl<Id: Copy> Clone for Tree<Id> {
    #[verus_spec(out => ensures out == *self,)]
    fn clone(&self) -> Self {
        *self
    }
}

verus! {

pub trait Augment {
    type Key: Copy;
    type Summary: Copy;
    type Query: Copy;

    spec fn below(a: Self::Key, b: Self::Key) -> bool;

    fn less(a: Self::Key, b: Self::Key) -> (r: bool)
        ensures
            r == Self::below(a, b),
    ;

    spec fn join(a: Self::Summary, b: Self::Summary) -> Self::Summary;

    fn combine(a: Self::Summary, b: Self::Summary) -> (r: Self::Summary)
        ensures
            r == Self::join(a, b),
    ;

    spec fn spread(query: Self::Query, summary: Self::Summary) -> bool;

    spec fn satisfies(query: Self::Query, summary: Self::Summary) -> bool;

    fn holds(query: Self::Query, summary: Self::Summary) -> (r: bool)
        ensures
            r == Self::satisfies(query, summary),
    ;

    proof fn lemma_monotone(query: Self::Query, a: Self::Summary, b: Self::Summary)
        requires
            Self::spread(query, a),
            Self::spread(query, b),
        ensures
            Self::spread(query, Self::join(a, b)),
            Self::satisfies(query, Self::join(a, b)) == (Self::satisfies(query, a)
                || Self::satisfies(query, b)),
    ;
}

pub trait Store<Id, A: Augment> {
    spec fn view(&self) -> Map<Id, Node<Id, A::Key, A::Summary>>;

    fn node(&self, id: Id) -> (r: Node<Id, A::Key, A::Summary>)
        ensures
            self.view().contains_key(id) ==> r == self.view()[id],
    ;

    fn set(&mut self, id: Id, node: Node<Id, A::Key, A::Summary>)
        ensures
            final(self).view() == old(self).view().insert(id, node),
    ;

    fn same(a: Id, b: Id) -> (r: bool)
        ensures
            r == (a == b),
    ;
}

impl<Id: Copy> Tree<Id> {
    pub exec const EMPTY: Self = Self::empty();

    pub const fn empty() -> (r: Self)
        ensures
            r.spec_root() is None,
            r.spec_first() is None,
    {
        Self { root: None, first: None }
    }

    pub fn first(&self) -> (r: Option<Id>)
        ensures
            r == self.spec_first(),
    {
        self.first
    }

    pub fn insert<A: Augment, S: Store<Id, A>>(&mut self, store: &mut S, id: Id) -> (r: bool)
        requires
            proof::valid::<A, Id>(*old(self), old(store).view()),
            old(store).view().contains_key(id),
            proof::ordered::<A, Id>(
                old(store).view(),
                proof::members(old(store).view(), old(self).spec_root()).insert(id),
            ),
            forall|j: Id| #[trigger]
                proof::members(old(store).view(), old(self).spec_root()).contains(j) && j != id
                    ==> old(store).view()[j].key != old(store).view()[id].key,
            proof::entries(old(store).view(), old(self).spec_root()).len() <= u64::MAX,
        ensures
            r == (old(store).view()[id].height == 0),
            proof::valid::<A, Id>(*final(self), final(store).view()),
            r ==> proof::members(final(store).view(), final(self).spec_root()) == proof::members(
                old(store).view(),
                old(self).spec_root(),
            ).insert(id),
            r ==> proof::entries(final(store).view(), final(self).spec_root()).len()
                == proof::entries(old(store).view(), old(self).spec_root()).len() + 1,
            r ==> proof::kept(
                old(store).view(),
                final(store).view(),
                proof::members(old(store).view(), old(self).spec_root()).insert(id),
            ),
            !r ==> *final(self) == *old(self) && final(store).view() == old(store).view(),
    {
        let ghost m0 = store.view();
        let ghost ids = proof::members(m0, self.root).insert(id);
        let ghost keys = proof::key_set(m0, ids);
        let new = store.node(id);
        if new.height != 0 {
            return false;
        }
        proof {
            proof::lemma_keyed(m0, self.root, ids);
            proof::lemma_key_set(m0, ids, id);
            proof::lemma_height_fits::<A, Id>(m0, self.root, None, None);
            proof::lemma_members::<A, Id>(m0, self.root, None, None);
            assert(!proof::members(m0, self.root).contains(id));
            assert forall|j: Id| #[trigger]
                proof::members(m0, self.root).contains(j) implies m0[j].key != new.key by {
                assert(j != id);
            }
        }
        let (root, leftmost) = insert_at::<A, Id, S>(
            store,
            self.root,
            id,
            new.key,
            Ghost((None, None)),
            Ghost(keys),
            Ghost(proof::height_of(m0, self.root)),
        );
        self.root = Some(root);
        if leftmost {
            self.first = Some(id);
        }
        true
    }

    pub fn remove<A: Augment, S: Store<Id, A>>(&mut self, store: &mut S, id: Id) -> (r: bool)
        requires
            proof::valid::<A, Id>(*old(self), old(store).view()),
            proof::ordered::<A, Id>(
                old(store).view(),
                proof::members(old(store).view(), old(self).spec_root()),
            ),
        ensures
            r == proof::members(old(store).view(), old(self).spec_root()).contains(id),
            proof::valid::<A, Id>(*final(self), final(store).view()),
            proof::members(final(store).view(), final(self).spec_root()) == proof::members(
                old(store).view(),
                old(self).spec_root(),
            ).remove(id),
            proof::kept(
                old(store).view(),
                final(store).view(),
                proof::members(old(store).view(), old(self).spec_root()),
            ),
            r ==> proof::entries(final(store).view(), final(self).spec_root()).len() + 1
                == proof::entries(old(store).view(), old(self).spec_root()).len(),
            r ==> final(store).view()[id].height == 0,
            !r ==> *final(self) == *old(self) && final(store).view() == old(store).view(),
    {
        let ghost m0 = store.view();
        let ghost ids = proof::members(m0, self.root);
        let ghost keys = proof::key_set(m0, ids);
        proof {
            proof::lemma_keyed(m0, self.root, ids);
            proof::lemma_members::<A, Id>(m0, self.root, None, None);
        }
        let mut gone = store.node(id);
        let Some((root, leftmost, first)) = remove_at::<A, Id, S>(
            store,
            self.root,
            gone.key,
            id,
            Ghost((None, None)),
            Ghost(keys),
            Ghost(proof::height_of(m0, self.root)),
        ) else {
            proof {
                assert(ids.remove(id) =~= ids);
            }
            return false;
        };
        let ghost m1 = store.view();
        proof {
            assert(m0.contains_key(id));
            assert(m1.dom().contains(id));
            assert(m1[id].key == gone.key && m1[id].own == gone.own);
        }
        gone.height = 0;
        store.set(id, gone);
        proof {
            let m2 = store.view();
            proof::lemma_set_kept(m1, id, gone, set![id]);
            assert forall|j: Id| #[trigger] proof::members(m1, root).contains(j) implies !set![
                id,
            ].contains(j) by {
                assert(ids.remove(id).contains(j));
            }
            proof::lemma_untouched::<A, Id>(m1, m2, root, None, None, set![id], keys);
            proof::lemma_kept_wider(m1, m2, set![id], ids);
            proof::lemma_kept_chain(m0, m1, m2, ids);
            assert(m2[id] == gone);
        }
        self.root = root;
        if leftmost {
            self.first = first;
        }
        true
    }

    // One descent: left while the left subtree's summary satisfies the query, else this node if
    // its own value does, else right.
    pub fn pick<A: Augment, S: Store<Id, A>>(&self, store: &S, query: A::Query) -> (r: Option<Id>)
        requires
            proof::valid::<A, Id>(*self, store.view()),
            proof::spread_on::<A, Id>(
                store.view(),
                proof::members(store.view(), self.spec_root()),
                query,
            ),
        ensures
            r == proof::first_where(
                proof::entries(store.view(), self.spec_root()),
                proof::eligible::<A, Id>(store.view(), query),
            ),
    {
        proof {
            proof::lemma_present::<A, Id>(store.view(), self.root, None, None);
        }
        match self.root {
            Some(i) => {
                let n = store.node(i);
                pick_at::<A, Id, S>(store, i, n, query, Ghost((None, None)))
            },
            None => None,
        }
    }

    pub fn next<A: Augment, S: Store<Id, A>>(&self, store: &S, id: Id) -> (r: Option<Id>)
        requires
            proof::valid::<A, Id>(*self, store.view()),
            proof::members(store.view(), self.spec_root()).contains(id),
            proof::ordered::<A, Id>(store.view(), proof::members(store.view(), self.spec_root())),
        ensures
            r == proof::first_where(
                proof::entries(store.view(), self.spec_root()),
                proof::above::<A, Id>(store.view(), store.view()[id].key),
            ),
    {
        let ghost m = store.view();
        let ghost ids = proof::members(m, self.root);
        let ghost keys = proof::key_set(m, ids);
        proof {
            proof::lemma_keyed(m, self.root, ids);
            proof::lemma_key_set(m, ids, id);
            proof::lemma_members::<A, Id>(m, self.root, None, None);
        }
        let key = store.node(id).key;
        next_at::<A, Id, S>(store, self.root, key, Ghost((None, None)), Ghost(keys))
    }
}

fn child<A: Augment, Id: Copy, S: Store<Id, A>>(
    store: &S,
    x: Option<Id>,
) -> (r: (u8, Option<A::Summary>))
    requires
        proof::present(store.view(), x),
    ensures
        r.0 as nat == proof::height_of(store.view(), x),
        r.1 == proof::summary_of(store.view(), x),
{
    match x {
        Some(j) => {
            let c = store.node(j);
            (c.height, Some(c.summary))
        },
        None => (0, None),
    }
}

fn joined<A: Augment, Id: Copy>(
    n: Node<Id, A::Key, A::Summary>,
    left: (u8, Option<A::Summary>),
    right: (u8, Option<A::Summary>),
) -> (r: Node<Id, A::Key, A::Summary>)
    requires
        left.0 < 255,
        right.0 < 255,
    ensures
        r.left == n.left,
        r.right == n.right,
        r.key == n.key,
        r.own == n.own,
        r.height as nat == 1 + proof::higher(left.0 as nat, right.0 as nat),
        r.summary == proof::summarize::<A>(left.1, n.own, right.1),
{
    let with_left = match left.1 {
        Some(s) => A::combine(s, n.own),
        None => n.own,
    };
    let summary = match right.1 {
        Some(s) => A::combine(with_left, s),
        None => with_left,
    };
    let height = if left.0 >= right.0 {
        left.0 + 1
    } else {
        right.0 + 1
    };
    Node { left: n.left, right: n.right, height, key: n.key, own: n.own, summary }
}

// Writes node `i` above its two children and rotates if they differ in height by two.
#[inline(never)]
fn balance<A: Augment, Id: Copy, S: Store<Id, A>>(
    store: &mut S,
    i: Id,
    n: Node<Id, A::Key, A::Summary>,
    Ghost(bounds): Ghost<Bounds<A::Key>>,
    Ghost(keys): Ghost<Set<A::Key>>,
) -> (r: Id)
    requires
        proof::joinable::<A, Id>(old(store).view(), i, n, bounds.0, bounds.1, keys),
        proof::height_of(old(store).view(), n.left) <= proof::height_of(old(store).view(), n.right)
            + 2,
        proof::height_of(old(store).view(), n.right) <= proof::height_of(old(store).view(), n.left)
            + 2,
    ensures
        proof::rebuilt::<A, Id>(
            old(store).view(),
            final(store).view(),
            i,
            n,
            r,
            bounds.0,
            bounds.1,
            keys,
        ),
        proof::rebalanced(
            proof::height_of(old(store).view(), n.left),
            proof::height_of(old(store).view(), n.right),
            proof::height_of(final(store).view(), Some(r)),
        ),
{
    let ghost m0 = store.view();
    let ghost lo = bounds.0;
    let ghost hi = bounds.1;
    proof {
        proof::lemma_present::<A, Id>(m0, n.left, lo, Some(n.key));
        proof::lemma_present::<A, Id>(m0, n.right, Some(n.key), hi);
    }
    let left = child::<A, Id, S>(store, n.left);
    let right = child::<A, Id, S>(store, n.right);
    if left.0 > right.0 + 1 {
        lean_left::<A, Id, S>(store, i, n, right, Ghost(bounds), Ghost(keys))
    } else if right.0 > left.0 + 1 {
        lean_right::<A, Id, S>(store, i, n, left, Ghost(bounds), Ghost(keys))
    } else {
        let fixed = joined::<A, Id>(n, left, right);
        store.set(i, fixed);
        proof {
            let m1 = store.view();
            let touched = proof::members(m0, n.left).union(proof::members(m0, n.right)).insert(i);
            proof::lemma_apart::<A, Id>(m0, i, n, lo, hi, keys);
            proof::lemma_set_kept(m0, i, fixed, set![i]);
            proof::lemma_untouched::<A, Id>(m0, m1, n.left, lo, Some(n.key), set![i], keys);
            proof::lemma_untouched::<A, Id>(m0, m1, n.right, Some(n.key), hi, set![i], keys);
            assert(m1[i] == fixed);
            assert(proof::avl::<A, Id>(m1, Some(i), lo, hi));
            assert(proof::members(m1, Some(i)) == touched);
            assert(proof::entries(m1, Some(i)) == proof::entries(m0, n.left) + seq![i]
                + proof::entries(m0, n.right));
            assert forall|j: Id| #[trigger] proof::members(m1, Some(i)).contains(j) implies keys.contains(
                m1[j].key,
            ) by {
                if j != i {
                    if proof::members(m0, n.left).contains(j) {
                        assert(proof::members(m1, n.left).contains(j));
                    } else {
                        assert(proof::members(m1, n.right).contains(j));
                    }
                }
            }
            proof::lemma_kept_wider(m0, m1, set![i], touched);
        }
        i
    }
}

// The left child is two higher than the right: one rotation, or two when the left child's inner
// subtree is the higher.
#[inline(never)]
fn lean_left<A: Augment, Id: Copy, S: Store<Id, A>>(
    store: &mut S,
    i: Id,
    n: Node<Id, A::Key, A::Summary>,
    right: (u8, Option<A::Summary>),
    Ghost(bounds): Ghost<Bounds<A::Key>>,
    Ghost(keys): Ghost<Set<A::Key>>,
) -> (r: Id)
    requires
        proof::joinable::<A, Id>(old(store).view(), i, n, bounds.0, bounds.1, keys),
        proof::height_of(old(store).view(), n.left) == proof::height_of(old(store).view(), n.right)
            + 2,
        right.0 as nat == proof::height_of(old(store).view(), n.right),
        right.1 == proof::summary_of(old(store).view(), n.right),
    ensures
        proof::rebuilt::<A, Id>(
            old(store).view(),
            final(store).view(),
            i,
            n,
            r,
            bounds.0,
            bounds.1,
            keys,
        ),
        proof::height_of(final(store).view(), Some(r)) == proof::height_of(
            old(store).view(),
            n.left,
        ) || proof::height_of(final(store).view(), Some(r)) == proof::height_of(
            old(store).view(),
            n.left,
        ) + 1,
{
    let ghost m0 = store.view();
    let ghost lo = bounds.0;
    let Some(l) = n.left else {
        proof {
            assert(false);
        }
        return i;
    };
    proof {
        proof::lemma_present::<A, Id>(m0, n.left, lo, Some(n.key));
    }
    let ln = store.node(l);
    proof {
        proof::lemma_node::<A, Id>(m0, l, lo, Some(n.key), keys);
        proof::lemma_present::<A, Id>(m0, ln.left, lo, Some(ln.key));
        proof::lemma_present::<A, Id>(m0, ln.right, Some(ln.key), Some(n.key));
    }
    let outer = child::<A, Id, S>(store, ln.left);
    let inner = child::<A, Id, S>(store, ln.right);
    if outer.0 >= inner.0 {
        lean_left_once::<A, Id, S>(store, i, n, ln, outer, inner, right, Ghost(bounds), Ghost(keys))
    } else {
        lean_left_twice::<A, Id, S>(store, i, n, ln, outer, right, Ghost(bounds), Ghost(keys))
    }
}

// One rotation to the right: the left child rises.
#[expect(clippy::too_many_arguments, reason = "a rotation reuses its caller's reads")]
fn lean_left_once<A: Augment, Id: Copy, S: Store<Id, A>>(
    store: &mut S,
    i: Id,
    n: Node<Id, A::Key, A::Summary>,
    ln: Node<Id, A::Key, A::Summary>,
    outer: (u8, Option<A::Summary>),
    inner: (u8, Option<A::Summary>),
    right: (u8, Option<A::Summary>),
    Ghost(bounds): Ghost<Bounds<A::Key>>,
    Ghost(keys): Ghost<Set<A::Key>>,
) -> (r: Id)
    requires
        proof::joinable::<A, Id>(old(store).view(), i, n, bounds.0, bounds.1, keys),
        proof::height_of(old(store).view(), n.left) == proof::height_of(old(store).view(), n.right)
            + 2,
        right.0 as nat == proof::height_of(old(store).view(), n.right),
        right.1 == proof::summary_of(old(store).view(), n.right),
        n.left is Some,
        n.left matches Some(j) ==> old(store).view()[j] == ln,
        outer.0 as nat == proof::height_of(old(store).view(), ln.left),
        outer.1 == proof::summary_of(old(store).view(), ln.left),
        inner.0 as nat == proof::height_of(old(store).view(), ln.right),
        inner.1 == proof::summary_of(old(store).view(), ln.right),
        outer.0 >= inner.0,
    ensures
        proof::rebuilt::<A, Id>(
            old(store).view(),
            final(store).view(),
            i,
            n,
            r,
            bounds.0,
            bounds.1,
            keys,
        ),
        proof::height_of(final(store).view(), Some(r)) == proof::height_of(
            old(store).view(),
            n.left,
        ) || proof::height_of(final(store).view(), Some(r)) == proof::height_of(
            old(store).view(),
            n.left,
        ) + 1,
{
    let ghost m0 = store.view();
    let ghost lo = bounds.0;
    let ghost hi = bounds.1;
    let ghost touched = proof::members(m0, n.left).union(proof::members(m0, n.right)).insert(i);
    let Some(l) = n.left else {
        proof {
            assert(false);
        }
        return i;
    };
    proof {
        proof::lemma_apart::<A, Id>(m0, i, n, lo, hi, keys);
        proof::lemma_node::<A, Id>(m0, l, lo, Some(n.key), keys);
        proof::lemma_apart::<A, Id>(m0, l, ln, lo, Some(n.key), keys);
        proof::lemma_present::<A, Id>(m0, ln.right, Some(ln.key), Some(n.key));
        assert(proof::members(m0, n.left).contains(l));
        assert(l != i);
        assert(!proof::members(m0, n.right).contains(l));
        assert(A::below(ln.key, n.key));
        if let Some(h) = hi {
            assert(A::below(ln.key, n.key) && A::below(n.key, h));
        }
    }
    let mut lower = n;
    lower.left = ln.right;
    let new_i = joined::<A, Id>(lower, inner, right);
    store.set(i, new_i);
    let ghost m1 = store.view();
    let mut upper = ln;
    upper.right = Some(i);
    let new_l = joined::<A, Id>(upper, outer, (new_i.height, Some(new_i.summary)));
    store.set(l, new_l);
    proof {
        let m2 = store.view();
        let changed = set![i, l];
        proof::lemma_set_kept(m0, i, new_i, changed);
        proof::lemma_set_kept(m1, l, new_l, changed);
        proof::lemma_kept_chain(m0, m1, m2, changed);
        assert forall|j: Id| #[trigger]
            proof::members(m0, ln.left).contains(j) implies !changed.contains(j) by {
            assert(proof::members(m0, n.left).contains(j));
        }
        assert forall|j: Id| #[trigger]
            proof::members(m0, ln.right).contains(j) implies !changed.contains(j) by {
            assert(proof::members(m0, n.left).contains(j));
        }
        assert forall|j: Id| #[trigger]
            proof::members(m0, n.right).contains(j) implies !changed.contains(j) by {
            if j == l {
                assert(proof::members(m0, n.left).contains(l));
            }
        }
        proof::lemma_untouched::<A, Id>(m0, m2, ln.left, lo, Some(ln.key), changed, keys);
        proof::lemma_untouched::<A, Id>(
            m0,
            m2,
            ln.right,
            Some(ln.key),
            Some(n.key),
            changed,
            keys,
        );
        proof::lemma_untouched::<A, Id>(m0, m2, n.right, Some(n.key), hi, changed, keys);
        assert(m2[i] == new_i);
        assert(m2[l] == new_l);
        assert(proof::avl::<A, Id>(m2, Some(i), Some(ln.key), hi));
        assert(proof::entries(m2, Some(i)) == proof::entries(m0, ln.right) + seq![i]
            + proof::entries(m0, n.right));
        assert(proof::members(m2, Some(i)) == proof::members(m0, ln.right).union(
            proof::members(m0, n.right),
        ).insert(i));
        assert(proof::avl::<A, Id>(m2, Some(l), lo, hi));
        assert(proof::entries(m2, Some(l)) =~= proof::entries(m0, n.left) + seq![i]
            + proof::entries(m0, n.right));
        assert(proof::members(m2, Some(l)) =~= touched);
        assert forall|j: Id| #[trigger] proof::members(m2, Some(l)).contains(j) implies keys.contains(
            m2[j].key,
        ) by {
            assert(touched.contains(j));
            if j != i && j != l {
                if proof::members(m0, n.left).contains(j) {
                    if proof::members(m0, ln.left).contains(j) {
                        assert(proof::members(m2, ln.left).contains(j));
                    } else {
                        assert(proof::members(m2, ln.right).contains(j));
                    }
                } else {
                    assert(proof::members(m2, n.right).contains(j));
                }
            }
        }
        proof::lemma_kept_wider(m0, m2, changed, touched);
    }
    l
}

// Two rotations: the left child's right child rises above both.
#[expect(clippy::too_many_arguments, reason = "a rotation reuses its caller's reads")]
fn lean_left_twice<A: Augment, Id: Copy, S: Store<Id, A>>(
    store: &mut S,
    i: Id,
    n: Node<Id, A::Key, A::Summary>,
    ln: Node<Id, A::Key, A::Summary>,
    outer: (u8, Option<A::Summary>),
    right: (u8, Option<A::Summary>),
    Ghost(bounds): Ghost<Bounds<A::Key>>,
    Ghost(keys): Ghost<Set<A::Key>>,
) -> (r: Id)
    requires
        proof::joinable::<A, Id>(old(store).view(), i, n, bounds.0, bounds.1, keys),
        proof::height_of(old(store).view(), n.left) == proof::height_of(old(store).view(), n.right)
            + 2,
        right.0 as nat == proof::height_of(old(store).view(), n.right),
        right.1 == proof::summary_of(old(store).view(), n.right),
        n.left is Some,
        n.left matches Some(j) ==> old(store).view()[j] == ln,
        outer.0 as nat == proof::height_of(old(store).view(), ln.left),
        outer.1 == proof::summary_of(old(store).view(), ln.left),
        proof::height_of(old(store).view(), ln.right) > outer.0 as nat,
    ensures
        proof::rebuilt::<A, Id>(
            old(store).view(),
            final(store).view(),
            i,
            n,
            r,
            bounds.0,
            bounds.1,
            keys,
        ),
        proof::height_of(final(store).view(), Some(r)) == proof::height_of(
            old(store).view(),
            n.left,
        ) || proof::height_of(final(store).view(), Some(r)) == proof::height_of(
            old(store).view(),
            n.left,
        ) + 1,
{
    let ghost m0 = store.view();
    let ghost lo = bounds.0;
    let ghost hi = bounds.1;
    let ghost touched = proof::members(m0, n.left).union(proof::members(m0, n.right)).insert(i);
    let Some(l) = n.left else {
        proof {
            assert(false);
        }
        return i;
    };
    proof {
        proof::lemma_apart::<A, Id>(m0, i, n, lo, hi, keys);
        proof::lemma_node::<A, Id>(m0, l, lo, Some(n.key), keys);
        proof::lemma_apart::<A, Id>(m0, l, ln, lo, Some(n.key), keys);
        proof::lemma_present::<A, Id>(m0, ln.right, Some(ln.key), Some(n.key));
        assert(proof::members(m0, n.left).contains(l));
        assert(l != i);
        assert(!proof::members(m0, n.right).contains(l));
        assert(A::below(ln.key, n.key));
        if let Some(h) = hi {
            assert(A::below(ln.key, n.key) && A::below(n.key, h));
        }
    }
    let Some(b) = ln.right else {
        proof {
            assert(false);
        }
        return i;
    };
    let bn = store.node(b);
    proof {
        proof::lemma_node::<A, Id>(m0, b, Some(ln.key), Some(n.key), keys);
        proof::lemma_apart::<A, Id>(m0, b, bn, Some(ln.key), Some(n.key), keys);
        proof::lemma_present::<A, Id>(m0, bn.left, Some(ln.key), Some(bn.key));
        proof::lemma_present::<A, Id>(m0, bn.right, Some(bn.key), Some(n.key));
        assert(proof::members(m0, ln.right).contains(b));
        assert(proof::members(m0, n.left).contains(b));
        assert(b != i);
        assert(b != l);
        if let Some(lb) = lo {
            assert(A::below(lb, ln.key) && A::below(ln.key, bn.key));
        }
        if let Some(h) = hi {
            assert(A::below(bn.key, n.key) && A::below(n.key, h));
        }
    }
    let inner_left = child::<A, Id, S>(store, bn.left);
    let inner_right = child::<A, Id, S>(store, bn.right);
    let mut left_part = ln;
    left_part.right = bn.left;
    let new_l = joined::<A, Id>(left_part, outer, inner_left);
    store.set(l, new_l);
    let ghost m1 = store.view();
    let mut right_part = n;
    right_part.left = bn.right;
    let new_i = joined::<A, Id>(right_part, inner_right, right);
    store.set(i, new_i);
    let ghost m2 = store.view();
    let mut top = bn;
    top.left = Some(l);
    top.right = Some(i);
    let new_b = joined::<A, Id>(
        top,
        (new_l.height, Some(new_l.summary)),
        (new_i.height, Some(new_i.summary)),
    );
    store.set(b, new_b);
    proof {
        let m3 = store.view();
        let changed = set![l, i, b];
        proof::lemma_set_kept(m0, l, new_l, changed);
        proof::lemma_set_kept(m1, i, new_i, changed);
        proof::lemma_set_kept(m2, b, new_b, changed);
        proof::lemma_kept_chain(m0, m1, m2, changed);
        proof::lemma_kept_chain(m0, m2, m3, changed);
        assert forall|j: Id| #[trigger]
            proof::members(m0, ln.left).contains(j) implies !changed.contains(j) by {
            assert(proof::members(m0, n.left).contains(j));
        }
        assert forall|j: Id| #[trigger]
            proof::members(m0, bn.left).contains(j) implies !changed.contains(j) by {
            assert(proof::members(m0, ln.right).contains(j));
            assert(proof::members(m0, n.left).contains(j));
        }
        assert forall|j: Id| #[trigger]
            proof::members(m0, bn.right).contains(j) implies !changed.contains(j) by {
            assert(proof::members(m0, ln.right).contains(j));
            assert(proof::members(m0, n.left).contains(j));
        }
        assert forall|j: Id| #[trigger]
            proof::members(m0, n.right).contains(j) implies !changed.contains(j) by {
            if j == l || j == b {
                assert(proof::members(m0, n.left).contains(j));
            }
        }
        proof::lemma_untouched::<A, Id>(m0, m3, ln.left, lo, Some(ln.key), changed, keys);
        proof::lemma_untouched::<A, Id>(
            m0,
            m3,
            bn.left,
            Some(ln.key),
            Some(bn.key),
            changed,
            keys,
        );
        proof::lemma_untouched::<A, Id>(
            m0,
            m3,
            bn.right,
            Some(bn.key),
            Some(n.key),
            changed,
            keys,
        );
        proof::lemma_untouched::<A, Id>(m0, m3, n.right, Some(n.key), hi, changed, keys);
        assert(m3[l] == new_l);
        assert(m3[i] == new_i);
        assert(m3[b] == new_b);
        assert(proof::avl::<A, Id>(m3, Some(l), lo, Some(bn.key)));
        assert(proof::avl::<A, Id>(m3, Some(i), Some(bn.key), hi));
        assert(proof::avl::<A, Id>(m3, Some(b), lo, hi));
        assert(proof::entries(m3, Some(l)) == proof::entries(m0, ln.left) + seq![l]
            + proof::entries(m0, bn.left));
        assert(proof::entries(m3, Some(i)) == proof::entries(m0, bn.right) + seq![i]
            + proof::entries(m0, n.right));
        assert(proof::entries(m3, Some(b)) =~= proof::entries(m0, n.left) + seq![i]
            + proof::entries(m0, n.right));
        assert(proof::members(m3, Some(l)) == proof::members(m0, ln.left).union(
            proof::members(m0, bn.left),
        ).insert(l));
        assert(proof::members(m3, Some(i)) == proof::members(m0, bn.right).union(
            proof::members(m0, n.right),
        ).insert(i));
        assert(proof::members(m3, Some(b)) =~= touched);
        assert forall|j: Id| #[trigger] proof::members(m3, Some(b)).contains(j) implies keys.contains(
            m3[j].key,
        ) by {
            assert(touched.contains(j));
            assert(m0.contains_key(j));
            if proof::members(m0, n.left).contains(j) {
                assert(keys.contains(m0[j].key));
            } else if j != i {
                assert(proof::members(m0, n.right).contains(j));
            }
        }
        proof::lemma_kept_wider(m0, m3, changed, touched);
    }
    b
}

// The mirror of `lean_left`.
#[inline(never)]
fn lean_right<A: Augment, Id: Copy, S: Store<Id, A>>(
    store: &mut S,
    i: Id,
    n: Node<Id, A::Key, A::Summary>,
    left: (u8, Option<A::Summary>),
    Ghost(bounds): Ghost<Bounds<A::Key>>,
    Ghost(keys): Ghost<Set<A::Key>>,
) -> (r: Id)
    requires
        proof::joinable::<A, Id>(old(store).view(), i, n, bounds.0, bounds.1, keys),
        proof::height_of(old(store).view(), n.right) == proof::height_of(old(store).view(), n.left)
            + 2,
        left.0 as nat == proof::height_of(old(store).view(), n.left),
        left.1 == proof::summary_of(old(store).view(), n.left),
    ensures
        proof::rebuilt::<A, Id>(
            old(store).view(),
            final(store).view(),
            i,
            n,
            r,
            bounds.0,
            bounds.1,
            keys,
        ),
        proof::height_of(final(store).view(), Some(r)) == proof::height_of(
            old(store).view(),
            n.right,
        ) || proof::height_of(final(store).view(), Some(r)) == proof::height_of(
            old(store).view(),
            n.right,
        ) + 1,
{
    let ghost m0 = store.view();
    let ghost hi = bounds.1;
    let Some(r) = n.right else {
        proof {
            assert(false);
        }
        return i;
    };
    proof {
        proof::lemma_present::<A, Id>(m0, n.right, Some(n.key), hi);
    }
    let rn = store.node(r);
    proof {
        proof::lemma_node::<A, Id>(m0, r, Some(n.key), hi, keys);
        proof::lemma_present::<A, Id>(m0, rn.left, Some(n.key), Some(rn.key));
        proof::lemma_present::<A, Id>(m0, rn.right, Some(rn.key), hi);
    }
    let outer = child::<A, Id, S>(store, rn.right);
    let inner = child::<A, Id, S>(store, rn.left);
    if outer.0 >= inner.0 {
        lean_right_once::<A, Id, S>(store, i, n, rn, outer, inner, left, Ghost(bounds), Ghost(keys))
    } else {
        lean_right_twice::<A, Id, S>(store, i, n, rn, outer, left, Ghost(bounds), Ghost(keys))
    }
}

// One rotation to the left: the right child rises.
#[expect(clippy::too_many_arguments, reason = "a rotation reuses its caller's reads")]
fn lean_right_once<A: Augment, Id: Copy, S: Store<Id, A>>(
    store: &mut S,
    i: Id,
    n: Node<Id, A::Key, A::Summary>,
    rn: Node<Id, A::Key, A::Summary>,
    outer: (u8, Option<A::Summary>),
    inner: (u8, Option<A::Summary>),
    left: (u8, Option<A::Summary>),
    Ghost(bounds): Ghost<Bounds<A::Key>>,
    Ghost(keys): Ghost<Set<A::Key>>,
) -> (r: Id)
    requires
        proof::joinable::<A, Id>(old(store).view(), i, n, bounds.0, bounds.1, keys),
        proof::height_of(old(store).view(), n.right) == proof::height_of(old(store).view(), n.left)
            + 2,
        left.0 as nat == proof::height_of(old(store).view(), n.left),
        left.1 == proof::summary_of(old(store).view(), n.left),
        n.right is Some,
        n.right matches Some(j) ==> old(store).view()[j] == rn,
        outer.0 as nat == proof::height_of(old(store).view(), rn.right),
        outer.1 == proof::summary_of(old(store).view(), rn.right),
        inner.0 as nat == proof::height_of(old(store).view(), rn.left),
        inner.1 == proof::summary_of(old(store).view(), rn.left),
        outer.0 >= inner.0,
    ensures
        proof::rebuilt::<A, Id>(
            old(store).view(),
            final(store).view(),
            i,
            n,
            r,
            bounds.0,
            bounds.1,
            keys,
        ),
        proof::height_of(final(store).view(), Some(r)) == proof::height_of(
            old(store).view(),
            n.right,
        ) || proof::height_of(final(store).view(), Some(r)) == proof::height_of(
            old(store).view(),
            n.right,
        ) + 1,
{
    let ghost m0 = store.view();
    let ghost lo = bounds.0;
    let ghost hi = bounds.1;
    let ghost touched = proof::members(m0, n.left).union(proof::members(m0, n.right)).insert(i);
    let Some(r) = n.right else {
        proof {
            assert(false);
        }
        return i;
    };
    proof {
        proof::lemma_apart::<A, Id>(m0, i, n, lo, hi, keys);
        proof::lemma_node::<A, Id>(m0, r, Some(n.key), hi, keys);
        proof::lemma_apart::<A, Id>(m0, r, rn, Some(n.key), hi, keys);
        proof::lemma_present::<A, Id>(m0, rn.left, Some(n.key), Some(rn.key));
        assert(proof::members(m0, n.right).contains(r));
        assert(r != i);
        assert(!proof::members(m0, n.left).contains(r));
        assert(A::below(n.key, rn.key));
        if let Some(lb) = lo {
            assert(A::below(lb, n.key) && A::below(n.key, rn.key));
        }
    }
    let mut lower = n;
    lower.right = rn.left;
    let new_i = joined::<A, Id>(lower, left, inner);
    store.set(i, new_i);
    let ghost m1 = store.view();
    let mut upper = rn;
    upper.left = Some(i);
    let new_r = joined::<A, Id>(upper, (new_i.height, Some(new_i.summary)), outer);
    store.set(r, new_r);
    proof {
        let m2 = store.view();
        let changed = set![i, r];
        proof::lemma_set_kept(m0, i, new_i, changed);
        proof::lemma_set_kept(m1, r, new_r, changed);
        proof::lemma_kept_chain(m0, m1, m2, changed);
        assert forall|j: Id| #[trigger]
            proof::members(m0, rn.right).contains(j) implies !changed.contains(j) by {
            assert(proof::members(m0, n.right).contains(j));
        }
        assert forall|j: Id| #[trigger]
            proof::members(m0, rn.left).contains(j) implies !changed.contains(j) by {
            assert(proof::members(m0, n.right).contains(j));
        }
        assert forall|j: Id| #[trigger]
            proof::members(m0, n.left).contains(j) implies !changed.contains(j) by {
            if j == r {
                assert(proof::members(m0, n.right).contains(r));
            }
        }
        proof::lemma_untouched::<A, Id>(m0, m2, rn.right, Some(rn.key), hi, changed, keys);
        proof::lemma_untouched::<A, Id>(
            m0,
            m2,
            rn.left,
            Some(n.key),
            Some(rn.key),
            changed,
            keys,
        );
        proof::lemma_untouched::<A, Id>(m0, m2, n.left, lo, Some(n.key), changed, keys);
        assert(m2[i] == new_i);
        assert(m2[r] == new_r);
        assert(proof::avl::<A, Id>(m2, Some(i), lo, Some(rn.key)));
        assert(proof::entries(m2, Some(i)) == proof::entries(m0, n.left) + seq![i]
            + proof::entries(m0, rn.left));
        assert(proof::members(m2, Some(i)) == proof::members(m0, n.left).union(
            proof::members(m0, rn.left),
        ).insert(i));
        assert(proof::avl::<A, Id>(m2, Some(r), lo, hi));
        assert(proof::entries(m2, Some(r)) =~= proof::entries(m0, n.left) + seq![i]
            + proof::entries(m0, n.right));
        assert(proof::members(m2, Some(r)) =~= touched);
        assert forall|j: Id| #[trigger] proof::members(m2, Some(r)).contains(j) implies keys.contains(
            m2[j].key,
        ) by {
            assert(touched.contains(j));
            assert(m0.contains_key(j));
            if proof::members(m0, n.right).contains(j) {
                assert(keys.contains(m0[j].key));
            } else if j != i {
                assert(proof::members(m0, n.left).contains(j));
            }
        }
        proof::lemma_kept_wider(m0, m2, changed, touched);
    }
    r
}

// Two rotations: the right child's left child rises above both.
#[expect(clippy::too_many_arguments, reason = "a rotation reuses its caller's reads")]
#[verifier::rlimit(40)]
fn lean_right_twice<A: Augment, Id: Copy, S: Store<Id, A>>(
    store: &mut S,
    i: Id,
    n: Node<Id, A::Key, A::Summary>,
    rn: Node<Id, A::Key, A::Summary>,
    outer: (u8, Option<A::Summary>),
    left: (u8, Option<A::Summary>),
    Ghost(bounds): Ghost<Bounds<A::Key>>,
    Ghost(keys): Ghost<Set<A::Key>>,
) -> (r: Id)
    requires
        proof::joinable::<A, Id>(old(store).view(), i, n, bounds.0, bounds.1, keys),
        proof::height_of(old(store).view(), n.right) == proof::height_of(old(store).view(), n.left)
            + 2,
        left.0 as nat == proof::height_of(old(store).view(), n.left),
        left.1 == proof::summary_of(old(store).view(), n.left),
        n.right is Some,
        n.right matches Some(j) ==> old(store).view()[j] == rn,
        outer.0 as nat == proof::height_of(old(store).view(), rn.right),
        outer.1 == proof::summary_of(old(store).view(), rn.right),
        proof::height_of(old(store).view(), rn.left) > outer.0 as nat,
    ensures
        proof::rebuilt::<A, Id>(
            old(store).view(),
            final(store).view(),
            i,
            n,
            r,
            bounds.0,
            bounds.1,
            keys,
        ),
        proof::height_of(final(store).view(), Some(r)) == proof::height_of(
            old(store).view(),
            n.right,
        ) || proof::height_of(final(store).view(), Some(r)) == proof::height_of(
            old(store).view(),
            n.right,
        ) + 1,
{
    let ghost m0 = store.view();
    let ghost lo = bounds.0;
    let ghost hi = bounds.1;
    let ghost touched = proof::members(m0, n.left).union(proof::members(m0, n.right)).insert(i);
    let Some(r) = n.right else {
        proof {
            assert(false);
        }
        return i;
    };
    proof {
        proof::lemma_apart::<A, Id>(m0, i, n, lo, hi, keys);
        proof::lemma_node::<A, Id>(m0, r, Some(n.key), hi, keys);
        proof::lemma_apart::<A, Id>(m0, r, rn, Some(n.key), hi, keys);
        proof::lemma_present::<A, Id>(m0, rn.left, Some(n.key), Some(rn.key));
        assert(proof::members(m0, n.right).contains(r));
        assert(r != i);
        assert(!proof::members(m0, n.left).contains(r));
        assert(A::below(n.key, rn.key));
        if let Some(lb) = lo {
            assert(A::below(lb, n.key) && A::below(n.key, rn.key));
        }
    }
    let Some(c) = rn.left else {
        proof {
            assert(false);
        }
        return i;
    };
    let cn = store.node(c);
    proof {
        proof::lemma_node::<A, Id>(m0, c, Some(n.key), Some(rn.key), keys);
        proof::lemma_apart::<A, Id>(m0, c, cn, Some(n.key), Some(rn.key), keys);
        proof::lemma_present::<A, Id>(m0, cn.left, Some(n.key), Some(cn.key));
        proof::lemma_present::<A, Id>(m0, cn.right, Some(cn.key), Some(rn.key));
        assert(proof::members(m0, rn.left).contains(c));
        assert(proof::members(m0, n.right).contains(c));
        assert(c != i);
        assert(c != r);
        if let Some(lb) = lo {
            assert(A::below(lb, n.key) && A::below(n.key, cn.key));
        }
        if let Some(h) = hi {
            assert(A::below(cn.key, rn.key) && A::below(rn.key, h));
        }
    }
    let inner_left = child::<A, Id, S>(store, cn.left);
    let inner_right = child::<A, Id, S>(store, cn.right);
    let mut left_part = n;
    left_part.right = cn.left;
    let new_i = joined::<A, Id>(left_part, left, inner_left);
    store.set(i, new_i);
    let ghost m1 = store.view();
    let mut right_part = rn;
    right_part.left = cn.right;
    let new_r = joined::<A, Id>(right_part, inner_right, outer);
    store.set(r, new_r);
    let ghost m2 = store.view();
    let mut top = cn;
    top.left = Some(i);
    top.right = Some(r);
    let new_c = joined::<A, Id>(
        top,
        (new_i.height, Some(new_i.summary)),
        (new_r.height, Some(new_r.summary)),
    );
    store.set(c, new_c);
    proof {
        let m3 = store.view();
        let changed = set![i, r, c];
        proof::lemma_set_kept(m0, i, new_i, changed);
        proof::lemma_set_kept(m1, r, new_r, changed);
        proof::lemma_set_kept(m2, c, new_c, changed);
        proof::lemma_kept_chain(m0, m1, m2, changed);
        proof::lemma_kept_chain(m0, m2, m3, changed);
        assert forall|j: Id| #[trigger]
            proof::members(m0, rn.right).contains(j) implies !changed.contains(j) by {
            assert(proof::members(m0, n.right).contains(j));
        }
        assert forall|j: Id| #[trigger]
            proof::members(m0, cn.left).contains(j) implies !changed.contains(j) by {
            assert(proof::members(m0, rn.left).contains(j));
            assert(proof::members(m0, n.right).contains(j));
        }
        assert forall|j: Id| #[trigger]
            proof::members(m0, cn.right).contains(j) implies !changed.contains(j) by {
            assert(proof::members(m0, rn.left).contains(j));
            assert(proof::members(m0, n.right).contains(j));
        }
        assert forall|j: Id| #[trigger]
            proof::members(m0, n.left).contains(j) implies !changed.contains(j) by {
            if j == r || j == c {
                assert(proof::members(m0, n.right).contains(j));
            }
        }
        proof::lemma_untouched::<A, Id>(m0, m3, rn.right, Some(rn.key), hi, changed, keys);
        proof::lemma_untouched::<A, Id>(
            m0,
            m3,
            cn.left,
            Some(n.key),
            Some(cn.key),
            changed,
            keys,
        );
        proof::lemma_untouched::<A, Id>(
            m0,
            m3,
            cn.right,
            Some(cn.key),
            Some(rn.key),
            changed,
            keys,
        );
        proof::lemma_untouched::<A, Id>(m0, m3, n.left, lo, Some(n.key), changed, keys);
        assert(m3[i] == new_i);
        assert(m3[r] == new_r);
        assert(m3[c] == new_c);
        assert(proof::avl::<A, Id>(m3, Some(i), lo, Some(cn.key)));
        assert(proof::avl::<A, Id>(m3, Some(r), Some(cn.key), hi));
        assert(proof::avl::<A, Id>(m3, Some(c), lo, hi));
        assert(proof::entries(m3, Some(i)) == proof::entries(m0, n.left) + seq![i]
            + proof::entries(m0, cn.left));
        assert(proof::entries(m3, Some(r)) == proof::entries(m0, cn.right) + seq![r]
            + proof::entries(m0, rn.right));
        assert(proof::entries(m3, Some(c)) =~= proof::entries(m0, n.left) + seq![i]
            + proof::entries(m0, n.right));
        assert(proof::members(m3, Some(i)) == proof::members(m0, n.left).union(
            proof::members(m0, cn.left),
        ).insert(i));
        assert(proof::members(m3, Some(r)) == proof::members(m0, cn.right).union(
            proof::members(m0, rn.right),
        ).insert(r));
        assert(proof::members(m3, Some(c)) =~= touched);
        assert forall|j: Id| #[trigger] proof::members(m3, Some(c)).contains(j) implies keys.contains(
            m3[j].key,
        ) by {
            assert(touched.contains(j));
            assert(m0.contains_key(j));
            if proof::members(m0, n.right).contains(j) {
                assert(keys.contains(m0[j].key));
            } else if j != i {
                assert(proof::members(m0, n.left).contains(j));
            }
        }
        proof::lemma_kept_wider(m0, m3, changed, touched);
    }
    c
}


fn insert_at<A: Augment, Id: Copy, S: Store<Id, A>>(
    store: &mut S,
    x: Option<Id>,
    id: Id,
    key: A::Key,
    Ghost(bounds): Ghost<Bounds<A::Key>>,
    Ghost(keys): Ghost<Set<A::Key>>,
    Ghost(h): Ghost<nat>,
) -> (r: (Id, bool))
    requires
        h == proof::height_of(old(store).view(), x),
        h < 255,
        proof::avl::<A, Id>(old(store).view(), x, bounds.0, bounds.1),
        proof::strict_order::<A>(keys),
        proof::keyed(old(store).view(), x, keys),
        proof::bound_in(bounds.0, keys),
        proof::bound_in(bounds.1, keys),
        old(store).view().contains_key(id),
        old(store).view()[id].key == key,
        keys.contains(key),
        proof::within::<A>(key, bounds.0, bounds.1),
        forall|j: Id| #[trigger]
            proof::members(old(store).view(), x).contains(j) ==> old(store).view()[j].key != key,
    ensures
        proof::grown::<A, Id>(
            old(store).view(),
            final(store).view(),
            x,
            id,
            r.0,
            r.1,
            bounds.0,
            bounds.1,
            keys,
        ),
    decreases h,
{
    let ghost m0 = store.view();
    let ghost lo = bounds.0;
    let ghost hi = bounds.1;
    let Some(i) = x else {
        let new = store.node(id);
        let fresh = Node {
            left: None,
            right: None,
            height: 1,
            key: new.key,
            own: new.own,
            summary: new.own,
        };
        store.set(id, fresh);
        proof {
            let m1 = store.view();
            proof::lemma_set_kept(m0, id, fresh, set![id]);
            assert(m1[id] == fresh);
            reveal_with_fuel(proof::avl, 2);
            reveal_with_fuel(proof::members, 2);
            reveal_with_fuel(proof::entries, 2);
            assert(proof::avl::<A, Id>(m1, Some(id), lo, hi));
            assert(proof::members(m1, Some(id)) =~= proof::members(m0, x).insert(id));
            assert(proof::entries(m1, Some(id)) =~= seq![id]);
            assert forall|j: Id| #[trigger] proof::members(m1, Some(id)).contains(j) implies keys.contains(
                m1[j].key,
            ) by {
                assert(j == id);
            }
        }
        return (id, true);
    };
    proof {
        proof::lemma_present::<A, Id>(m0, x, lo, hi);
    }
    let n = store.node(i);
    proof {
        proof::lemma_node::<A, Id>(m0, i, lo, hi, keys);
        proof::lemma_apart::<A, Id>(m0, i, n, lo, hi, keys);
        assert(proof::members(m0, x).contains(i));
        assert(n.key != key);
        assert(!proof::members(m0, x).contains(id));
        assert(id != i);
        assert forall|j: Id| #[trigger] proof::members(m0, n.left).contains(j) implies m0[j].key
            != key by {
            assert(proof::members(m0, x).contains(j));
        }
        assert forall|j: Id| #[trigger] proof::members(m0, n.right).contains(j) implies m0[j].key
            != key by {
            assert(proof::members(m0, x).contains(j));
        }
    }
    if A::less(key, n.key) {
        let (c, leftmost) = insert_at::<A, Id, S>(
            store,
            n.left,
            id,
            key,
            Ghost((lo, Some(n.key))),
            Ghost(keys),
            Ghost(proof::height_of(m0, n.left)),
        );
        let ghost m1 = store.view();
        let ghost grown_left = proof::members(m0, n.left).insert(id);
        proof {
            assert forall|j: Id| #[trigger]
                proof::members(m0, n.right).contains(j) implies !grown_left.contains(j) by {
                assert(proof::members(m0, x).contains(j));
            }
            proof::lemma_untouched::<A, Id>(m0, m1, n.right, Some(n.key), hi, grown_left, keys);
            assert(!grown_left.contains(i));
            assert(m1[i] == m0[i]);
        }
        let mut nn = n;
        nn.left = Some(c);
        let r = balance::<A, Id, S>(store, i, nn, Ghost((lo, hi)), Ghost(keys));
        proof {
            let m2 = store.view();
            let touched = proof::members(m0, x).insert(id);
            let el = proof::entries(m0, n.left);
            let ec = proof::entries(m1, Some(c));
            let er = proof::entries(m0, n.right);
            proof::lemma_kept_wider(m0, m1, grown_left, touched);
            proof::lemma_kept_wider(
                m1,
                m2,
                proof::members(m1, Some(c)).union(proof::members(m1, n.right)).insert(i),
                touched,
            );
            proof::lemma_kept_chain(m0, m1, m2, touched);
            assert(proof::members(m2, Some(r)) =~= touched);
            assert(proof::entries(m2, Some(r)) == ec + seq![i] + er);
            assert(proof::entries(m2, Some(r))[0] == ec[0]);
            if !leftmost {
                assert(proof::entries(m0, x) == el + seq![i] + er);
                assert((el + seq![i])[0] == el[0]);
                assert(proof::entries(m0, x)[0] == el[0]);
            }
        }
        (r, leftmost)
    } else {
        proof {
            assert(A::below(n.key, key));
        }
        let (c, _) = insert_at::<A, Id, S>(
            store,
            n.right,
            id,
            key,
            Ghost((Some(n.key), hi)),
            Ghost(keys),
            Ghost(proof::height_of(m0, n.right)),
        );
        let ghost m1 = store.view();
        let ghost grown_right = proof::members(m0, n.right).insert(id);
        proof {
            assert forall|j: Id| #[trigger]
                proof::members(m0, n.left).contains(j) implies !grown_right.contains(j) by {
                assert(proof::members(m0, x).contains(j));
            }
            proof::lemma_untouched::<A, Id>(m0, m1, n.left, lo, Some(n.key), grown_right, keys);
            assert(!grown_right.contains(i));
            assert(m1[i] == m0[i]);
        }
        let mut nn = n;
        nn.right = Some(c);
        let r = balance::<A, Id, S>(store, i, nn, Ghost((lo, hi)), Ghost(keys));
        proof {
            let m2 = store.view();
            let touched = proof::members(m0, x).insert(id);
            let el = proof::entries(m0, n.left);
            let ec = proof::entries(m1, Some(c));
            proof::lemma_kept_wider(m0, m1, grown_right, touched);
            proof::lemma_kept_wider(
                m1,
                m2,
                proof::members(m1, n.left).union(proof::members(m1, Some(c))).insert(i),
                touched,
            );
            proof::lemma_kept_chain(m0, m1, m2, touched);
            assert(proof::members(m2, Some(r)) =~= touched);
            assert(proof::entries(m2, Some(r)) == el + seq![i] + ec);
            if el.len() > 0 {
                assert(proof::entries(m2, Some(r))[0] == el[0]);
                assert(proof::entries(m0, x)[0] == el[0]);
            } else {
                assert(proof::entries(m2, Some(r))[0] == i);
                assert(proof::entries(m0, x)[0] == i);
            }
        }
        (r, false)
    }
}

fn remove_at<A: Augment, Id: Copy, S: Store<Id, A>>(
    store: &mut S,
    x: Option<Id>,
    key: A::Key,
    id: Id,
    Ghost(bounds): Ghost<Bounds<A::Key>>,
    Ghost(keys): Ghost<Set<A::Key>>,
    Ghost(h): Ghost<nat>,
) -> (r: Option<(Option<Id>, bool, Option<Id>)>)
    requires
        h == proof::height_of(old(store).view(), x),
        proof::avl::<A, Id>(old(store).view(), x, bounds.0, bounds.1),
        proof::strict_order::<A>(keys),
        proof::keyed(old(store).view(), x, keys),
        proof::bound_in(bounds.0, keys),
        proof::bound_in(bounds.1, keys),
        proof::members(old(store).view(), x).contains(id) ==> old(store).view()[id].key == key,
    ensures
        match r {
            Some(t) => proof::members(old(store).view(), x).contains(id) && proof::shrunk::<A, Id>(
                old(store).view(),
                final(store).view(),
                x,
                id,
                t.0,
                t.1,
                t.2,
                bounds.0,
                bounds.1,
                keys,
            ),
            None => !proof::members(old(store).view(), x).contains(id) && final(store).view()
                == old(store).view(),
        },
    decreases h,
{
    let ghost m0 = store.view();
    let ghost lo = bounds.0;
    let ghost hi = bounds.1;
    let i = x?;
    proof {
        proof::lemma_present::<A, Id>(m0, x, lo, hi);
    }
    let n = store.node(i);
    proof {
        proof::lemma_node::<A, Id>(m0, i, lo, hi, keys);
        proof::lemma_apart::<A, Id>(m0, i, n, lo, hi, keys);
        proof::lemma_members::<A, Id>(m0, n.left, lo, Some(n.key));
        assert(!A::below(n.key, n.key));
    }
    if A::less(key, n.key) {
        proof {
            assert(proof::members(m0, x).contains(id) ==> proof::members(m0, n.left).contains(id))
                by {
                if proof::members(m0, x).contains(id) {
                    assert(keys.contains(key));
                    assert(!A::below(key, key));
                    if proof::members(m0, n.right).contains(id) {
                        assert(A::below(n.key, key) && A::below(key, n.key));
                    }
                    assert(id != i);
                }
            }
        }
        let (c, leftmost, first) = remove_at::<A, Id, S>(
            store,
            n.left,
            key,
            id,
            Ghost((lo, Some(n.key))),
            Ghost(keys),
            Ghost(proof::height_of(m0, n.left)),
        )?;
        let ghost m1 = store.view();
        proof {
            assert(proof::members(m0, n.left).contains(id));
            assert(id != i);
            assert(!proof::members(m0, n.right).contains(id));
            proof::lemma_untouched::<A, Id>(
                m0,
                m1,
                n.right,
                Some(n.key),
                hi,
                proof::members(m0, n.left),
                keys,
            );
            assert(m1[i] == m0[i]);
        }
        let mut nn = n;
        nn.left = c;
        let r = balance::<A, Id, S>(store, i, nn, Ghost((lo, hi)), Ghost(keys));
        let first = if first.is_none() {
            Some(i)
        } else {
            first
        };
        proof {
            let m2 = store.view();
            let all = proof::members(m0, x);
            let el = proof::entries(m0, n.left);
            let ec = proof::entries(m1, c);
            let er = proof::entries(m0, n.right);
            if el.len() > 0 {
                assert(proof::entries(m0, x)[0] == el[0]);
            }
            proof::lemma_kept_wider(m0, m1, proof::members(m0, n.left), all);
            proof::lemma_kept_wider(
                m1,
                m2,
                proof::members(m1, c).union(proof::members(m1, n.right)).insert(i),
                all,
            );
            proof::lemma_kept_chain(m0, m1, m2, all);
            assert(proof::members(m2, Some(r)) =~= all.remove(id));
            assert(proof::entries(m2, Some(r)) == ec + seq![i] + er);
            if ec.len() > 0 {
                assert(proof::entries(m2, Some(r))[0] == ec[0]);
            } else {
                assert(proof::entries(m2, Some(r))[0] == i);
            }
        }
        Some((Some(r), leftmost, first))
    } else if A::less(n.key, key) {
        proof {
            assert(proof::members(m0, x).contains(id) ==> proof::members(m0, n.right).contains(id))
                by {
                if proof::members(m0, x).contains(id) {
                    assert(keys.contains(key));
                    assert(!A::below(key, key));
                    if proof::members(m0, n.left).contains(id) {
                        assert(A::below(key, n.key) && A::below(n.key, key));
                    }
                    assert(id != i);
                }
            }
        }
        let (c, _, _) = remove_at::<A, Id, S>(
            store,
            n.right,
            key,
            id,
            Ghost((Some(n.key), hi)),
            Ghost(keys),
            Ghost(proof::height_of(m0, n.right)),
        )?;
        let ghost m1 = store.view();
        proof {
            assert(proof::members(m0, n.right).contains(id));
            assert(id != i);
            assert(!proof::members(m0, n.left).contains(id));
            proof::lemma_untouched::<A, Id>(
                m0,
                m1,
                n.left,
                lo,
                Some(n.key),
                proof::members(m0, n.right),
                keys,
            );
            assert(m1[i] == m0[i]);
        }
        let mut nn = n;
        nn.right = c;
        let r = balance::<A, Id, S>(store, i, nn, Ghost((lo, hi)), Ghost(keys));
        proof {
            let m2 = store.view();
            let all = proof::members(m0, x);
            let el = proof::entries(m0, n.left);
            let ec = proof::entries(m1, c);
            proof::lemma_kept_wider(m0, m1, proof::members(m0, n.right), all);
            proof::lemma_kept_wider(
                m1,
                m2,
                proof::members(m1, n.left).union(proof::members(m1, c)).insert(i),
                all,
            );
            proof::lemma_kept_chain(m0, m1, m2, all);
            assert(proof::members(m2, Some(r)) =~= all.remove(id));
            assert(proof::entries(m2, Some(r)) == el + seq![i] + ec);
            if el.len() > 0 {
                assert(proof::entries(m2, Some(r))[0] == el[0]);
                assert(proof::entries(m0, x)[0] == el[0]);
            } else {
                assert(proof::entries(m2, Some(r))[0] == i);
                assert(proof::entries(m0, x)[0] == i);
            }
        }
        Some((Some(r), false, None))
    } else if !S::same(i, id) {
        proof {
            assert(!proof::members(m0, x).contains(id)) by {
                if proof::members(m0, x).contains(id) {
                    if proof::members(m0, n.left).contains(id) {
                        assert(A::below(key, n.key));
                    }
                    if proof::members(m0, n.right).contains(id) {
                        assert(A::below(n.key, key));
                    }
                    assert(id == i);
                }
            }
        }
        None
    } else {
        proof {
            assert(id == i);
            assert(proof::members(m0, n.left).union(proof::members(m0, n.right)) =~= proof::members(
                m0,
                x,
            ).remove(id));
        }
        match (n.left, n.right) {
            (None, _) => {
                proof {
                    proof::lemma_widen_lo::<A, Id>(m0, n.right, n.key, hi, lo, keys);
                    assert(proof::members(m0, n.right) =~= proof::members(m0, x).remove(id));
                    assert(proof::entries(m0, x) =~= seq![i] + proof::entries(m0, n.right));
                    if let Some(rr) = n.right {
                        proof::lemma_leaf::<A, Id>(m0, rr, Some(n.key), hi);
                    }
                }
                Some((n.right, true, n.right))
            },
            (Some(_), None) => {
                proof {
                    let el = proof::entries(m0, n.left);
                    proof::lemma_widen_hi::<A, Id>(m0, n.left, lo, n.key, hi, keys);
                    assert(proof::members(m0, n.left) =~= proof::members(m0, x).remove(id));
                    assert(proof::entries(m0, x) =~= el + seq![i]);
                    assert(el.len() > 0);
                    assert((el + seq![i])[0] == el[0]);
                }
                Some((n.left, false, None))
            },
            (Some(_), Some(rr)) => {
                proof {
                    proof::lemma_present::<A, Id>(m0, n.right, Some(n.key), hi);
                }
                let (s, rest) = remove_min::<A, Id, S>(
                    store,
                    rr,
                    Ghost((Some(n.key), hi)),
                    Ghost(keys),
                    Ghost(proof::height_of(m0, n.right)),
                );
                let ghost m1 = store.view();
                let ghost ks = m0[s].key;
                proof {
                    proof::lemma_untouched::<A, Id>(
                        m0,
                        m1,
                        n.left,
                        lo,
                        Some(n.key),
                        proof::members(m0, n.right),
                        keys,
                    );
                    proof::lemma_widen_hi::<A, Id>(m1, n.left, lo, n.key, Some(ks), keys);
                    assert(m1.contains_key(s));
                    assert(m1[s].key == ks);
                    assert(m1[s].own == m0[s].own);
                    if let Some(lb) = lo {
                        assert(A::below(lb, n.key) && A::below(n.key, ks));
                    }
                }
                let sn = store.node(s);
                let mut ns = sn;
                ns.left = n.left;
                ns.right = rest;
                let r = balance::<A, Id, S>(store, s, ns, Ghost((lo, hi)), Ghost(keys));
                proof {
                    let m2 = store.view();
                    let all = proof::members(m0, x);
                    let el = proof::entries(m0, n.left);
                    proof::lemma_kept_wider(m0, m1, proof::members(m0, n.right), all);
                    proof::lemma_kept_wider(
                        m1,
                        m2,
                        proof::members(m1, n.left).union(proof::members(m1, rest)).insert(s),
                        all,
                    );
                    proof::lemma_kept_chain(m0, m1, m2, all);
                    assert(proof::members(m2, Some(r)) =~= all.remove(id));
                    assert(proof::entries(m2, Some(r)) == el + seq![s] + proof::entries(m1, rest));
                    assert(proof::entries(m2, Some(r))[0] == el[0]);
                    assert(proof::entries(m0, x)[0] == el[0]);
                }
                Some((Some(r), false, None))
            },
        }
    }
}

fn remove_min<A: Augment, Id: Copy, S: Store<Id, A>>(
    store: &mut S,
    x: Id,
    Ghost(bounds): Ghost<Bounds<A::Key>>,
    Ghost(keys): Ghost<Set<A::Key>>,
    Ghost(h): Ghost<nat>,
) -> (r: (Id, Option<Id>))
    requires
        h == proof::height_of(old(store).view(), Some(x)),
        proof::avl::<A, Id>(old(store).view(), Some(x), bounds.0, bounds.1),
        proof::strict_order::<A>(keys),
        proof::keyed(old(store).view(), Some(x), keys),
        proof::bound_in(bounds.0, keys),
        proof::bound_in(bounds.1, keys),
    ensures
        proof::trimmed::<A, Id>(
            old(store).view(),
            final(store).view(),
            x,
            r.0,
            r.1,
            bounds.0,
            bounds.1,
            keys,
        ),
    decreases h,
{
    let ghost m0 = store.view();
    let ghost lo = bounds.0;
    let ghost hi = bounds.1;
    proof {
        proof::lemma_present::<A, Id>(m0, Some(x), lo, hi);
    }
    let n = store.node(x);
    proof {
        proof::lemma_node::<A, Id>(m0, x, lo, hi, keys);
        proof::lemma_apart::<A, Id>(m0, x, n, lo, hi, keys);
    }
    let Some(l) = n.left else {
        proof {
            assert(proof::entries(m0, Some(x)) =~= seq![x] + proof::entries(m0, n.right));
            assert(proof::members(m0, n.right) =~= proof::members(m0, Some(x)).remove(x));
        }
        return (x, n.right);
    };
    proof {
        proof::lemma_present::<A, Id>(m0, n.left, lo, Some(n.key));
    }
    let (s, rest) = remove_min::<A, Id, S>(
        store,
        l,
        Ghost((lo, Some(n.key))),
        Ghost(keys),
        Ghost(proof::height_of(m0, n.left)),
    );
    let ghost m1 = store.view();
    let ghost ks = m0[s].key;
    proof {
        proof::lemma_untouched::<A, Id>(
            m0,
            m1,
            n.right,
            Some(n.key),
            hi,
            proof::members(m0, n.left),
            keys,
        );
        assert(proof::members(m0, n.left).contains(s));
        assert(m1[x] == m0[x]);
    }
    let mut nn = n;
    nn.left = rest;
    let r = balance::<A, Id, S>(store, x, nn, Ghost((Some(ks), hi)), Ghost(keys));
    proof {
        let m2 = store.view();
        let all = proof::members(m0, Some(x));
        proof::lemma_kept_wider(m0, m1, proof::members(m0, n.left), all);
        proof::lemma_kept_wider(
            m1,
            m2,
            proof::members(m1, rest).union(proof::members(m1, n.right)).insert(x),
            all,
        );
        proof::lemma_kept_chain(m0, m1, m2, all);
        assert(proof::members(m2, Some(r)) =~= all.remove(s));
        assert(proof::entries(m0, Some(x)) =~= seq![s] + proof::entries(m2, Some(r)));
    }
    (s, Some(r))
}

fn pick_at<A: Augment, Id: Copy, S: Store<Id, A>>(
    store: &S,
    i: Id,
    n: Node<Id, A::Key, A::Summary>,
    query: A::Query,
    Ghost(bounds): Ghost<Bounds<A::Key>>,
) -> (r: Option<Id>)
    requires
        proof::avl::<A, Id>(store.view(), Some(i), bounds.0, bounds.1),
        store.view()[i] == n,
        proof::spread_on::<A, Id>(store.view(), proof::members(store.view(), Some(i)), query),
    ensures
        r == proof::first_where(
            proof::entries(store.view(), Some(i)),
            proof::eligible::<A, Id>(store.view(), query),
        ),
    decreases proof::height_of(store.view(), Some(i)),
{
    let ghost m = store.view();
    let ghost p = proof::eligible::<A, Id>(m, query);
    proof {
        assert(proof::avl::<A, Id>(m, n.left, bounds.0, Some(n.key)));
        assert(proof::avl::<A, Id>(m, n.right, Some(n.key), bounds.1));
        assert(proof::entries(m, Some(i)) == proof::entries(m, n.left) + seq![i] + proof::entries(
            m,
            n.right,
        ));
        proof::lemma_first_where_split(proof::entries(m, n.left), i, proof::entries(m, n.right), p);
        proof::lemma_spread_children::<A, Id>(m, i, bounds.0, bounds.1, query);
        proof::lemma_summary::<A, Id>(m, n.left, bounds.0, Some(n.key), query);
        proof::lemma_present::<A, Id>(m, n.left, bounds.0, Some(n.key));
        proof::lemma_present::<A, Id>(m, n.right, Some(n.key), bounds.1);
    }
    if let Some(l) = n.left {
        let ln = store.node(l);
        if A::holds(query, ln.summary) {
            return pick_at::<A, Id, S>(store, l, ln, query, Ghost((bounds.0, Some(n.key))));
        }
    }
    if A::holds(query, n.own) {
        return Some(i);
    }
    match n.right {
        Some(r) => {
            let rn = store.node(r);
            pick_at::<A, Id, S>(store, r, rn, query, Ghost((Some(n.key), bounds.1)))
        },
        None => None,
    }
}

fn next_at<A: Augment, Id: Copy, S: Store<Id, A>>(
    store: &S,
    x: Option<Id>,
    key: A::Key,
    Ghost(bounds): Ghost<Bounds<A::Key>>,
    Ghost(keys): Ghost<Set<A::Key>>,
) -> (r: Option<Id>)
    requires
        proof::avl::<A, Id>(store.view(), x, bounds.0, bounds.1),
        proof::strict_order::<A>(keys),
        proof::keyed(store.view(), x, keys),
        proof::bound_in(bounds.0, keys),
        proof::bound_in(bounds.1, keys),
        keys.contains(key),
    ensures
        r == proof::first_where(
            proof::entries(store.view(), x),
            proof::above::<A, Id>(store.view(), key),
        ),
    decreases proof::height_of(store.view(), x),
{
    let ghost m = store.view();
    let ghost p = proof::above::<A, Id>(m, key);
    let ghost lo = bounds.0;
    let ghost hi = bounds.1;
    match x {
        Some(i) => {
            proof {
                proof::lemma_present::<A, Id>(m, x, lo, hi);
            }
            let n = store.node(i);
            proof {
                proof::lemma_node::<A, Id>(m, i, lo, hi, keys);
                proof::lemma_apart::<A, Id>(m, i, n, lo, hi, keys);
                proof::lemma_members::<A, Id>(m, n.left, lo, Some(n.key));
                proof::lemma_first_where_split(
                    proof::entries(m, n.left),
                    i,
                    proof::entries(m, n.right),
                    p,
                );
                assert(p(i) == A::below(key, n.key));
            }
            if A::less(key, n.key) {
                let found = next_at::<A, Id, S>(
                    store,
                    n.left,
                    key,
                    Ghost((lo, Some(n.key))),
                    Ghost(keys),
                );
                if found.is_some() {
                    found
                } else {
                    Some(i)
                }
            } else {
                proof {
                    let el = proof::entries(m, n.left);
                    assert forall|k: int| 0 <= k < el.len() implies !p(#[trigger] el[k]) by {
                        let j = el[k];
                        assert(proof::members(m, n.left).contains(j));
                        if A::below(key, m[j].key) {
                            assert(A::below(key, m[j].key) && A::below(m[j].key, n.key));
                        }
                    }
                    proof::lemma_first_where_none(el, p);
                }
                next_at::<A, Id, S>(store, n.right, key, Ghost((Some(n.key), hi)), Ghost(keys))
            }
        },
        None => None,
    }
}

} // verus!
