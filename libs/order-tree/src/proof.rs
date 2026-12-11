use vstd::prelude::verus;
#[cfg(verus_only)]
use vstd::prelude::*;

use crate::Tree;
#[cfg(verus_only)]
use crate::{Augment, Node};

verus! {

impl<Id> Tree<Id> {
    pub open(crate) spec fn spec_root(self) -> Option<Id> {
        self.root
    }

    pub open(crate) spec fn spec_first(self) -> Option<Id> {
        self.first
    }
}

pub open spec fn higher(a: nat, b: nat) -> nat {
    if a >= b {
        a
    } else {
        b
    }
}

pub open spec fn balanced(a: nat, b: nat) -> bool {
    a <= b + 1 && b <= a + 1
}

pub open spec fn rebalanced(left: nat, right: nat, height: nat) -> bool {
    if balanced(left, right) {
        height == 1 + higher(left, right)
    } else {
        height == higher(left, right) || height == higher(left, right) + 1
    }
}

pub open spec fn height_of<Id, K, S>(m: Map<Id, Node<Id, K, S>>, x: Option<Id>) -> nat {
    match x {
        Some(i) => m[i].height as nat,
        None => 0,
    }
}

pub open spec fn summary_of<Id, K, S>(m: Map<Id, Node<Id, K, S>>, x: Option<Id>) -> Option<S> {
    match x {
        Some(i) => Some(m[i].summary),
        None => None,
    }
}

pub open spec fn present<Id, K, S>(m: Map<Id, Node<Id, K, S>>, x: Option<Id>) -> bool {
    match x {
        Some(i) => m.contains_key(i),
        None => true,
    }
}

pub open spec fn summarize<A: Augment>(
    left: Option<A::Summary>,
    own: A::Summary,
    right: Option<A::Summary>,
) -> A::Summary {
    let with_left = match left {
        Some(l) => A::join(l, own),
        None => own,
    };
    match right {
        Some(r) => A::join(with_left, r),
        None => with_left,
    }
}

pub open spec fn within<A: Augment>(key: A::Key, lo: Option<A::Key>, hi: Option<A::Key>) -> bool {
    (match lo {
        Some(l) => A::below(l, key),
        None => true,
    }) && (match hi {
        Some(h) => A::below(key, h),
        None => true,
    })
}

pub open spec fn bound_in<K>(bound: Option<K>, keys: Set<K>) -> bool {
    match bound {
        Some(k) => keys.contains(k),
        None => true,
    }
}

// Search, Balance, Summaries: the subtree at `x` is a search tree whose keys lie strictly
// between `lo` and `hi`, every node's height is one more than its higher child's, siblings differ
// in height by at most one, and every summary joins the node's own value with its children's.
pub open spec fn avl<A: Augment, Id>(
    m: Map<Id, Node<Id, A::Key, A::Summary>>,
    x: Option<Id>,
    lo: Option<A::Key>,
    hi: Option<A::Key>,
) -> bool
    decreases height_of(m, x),
{
    match x {
        None => true,
        Some(i) => {
            let n = m[i];
            if m.contains_key(i) && height_of(m, n.left) < height_of(m, x) && height_of(m, n.right)
                < height_of(m, x) {
                &&& n.height as nat == 1 + higher(height_of(m, n.left), height_of(m, n.right))
                &&& balanced(height_of(m, n.left), height_of(m, n.right))
                &&& n.summary == summarize::<A>(
                    summary_of(m, n.left),
                    n.own,
                    summary_of(m, n.right),
                )
                &&& within::<A>(n.key, lo, hi)
                &&& avl::<A, Id>(m, n.left, lo, Some(n.key))
                &&& avl::<A, Id>(m, n.right, Some(n.key), hi)
            } else {
                false
            }
        },
    }
}

pub open spec fn members<Id, K, S>(m: Map<Id, Node<Id, K, S>>, x: Option<Id>) -> Set<Id>
    decreases height_of(m, x),
{
    match x {
        None => Set::empty(),
        Some(i) => {
            let n = m[i];
            if height_of(m, n.left) < height_of(m, x) && height_of(m, n.right) < height_of(m, x) {
                members(m, n.left).union(members(m, n.right)).insert(i)
            } else {
                Set::empty().insert(i)
            }
        },
    }
}

// The subtree's ids in key order.
pub open spec fn entries<Id, K, S>(m: Map<Id, Node<Id, K, S>>, x: Option<Id>) -> Seq<Id>
    decreases height_of(m, x),
{
    match x {
        None => Seq::empty(),
        Some(i) => {
            let n = m[i];
            if height_of(m, n.left) < height_of(m, x) && height_of(m, n.right) < height_of(m, x) {
                entries(m, n.left) + seq![i] + entries(m, n.right)
            } else {
                seq![i]
            }
        },
    }
}

pub open spec fn keyed<Id, K, S>(m: Map<Id, Node<Id, K, S>>, x: Option<Id>, keys: Set<K>) -> bool {
    forall|j: Id| #[trigger] members(m, x).contains(j) ==> keys.contains(m[j].key)
}

// Keys compare as a strict total order only within one tree: wrapping deadlines do so while
// they all lie within half the ring.
pub open spec fn strict_order<A: Augment>(keys: Set<A::Key>) -> bool {
    &&& forall|a: A::Key| #[trigger] keys.contains(a) ==> !A::below(a, a)
    &&& forall|a: A::Key, b: A::Key, c: A::Key|
        #![trigger A::below(a, b), A::below(b, c)]
        keys.contains(a) && keys.contains(b) && keys.contains(c) && A::below(a, b) && A::below(b, c)
            ==> A::below(a, c)
    &&& forall|a: A::Key, b: A::Key|
        #![trigger keys.contains(a), keys.contains(b)]
        keys.contains(a) && keys.contains(b) && a != b ==> A::below(a, b) || A::below(b, a)
}

pub open spec fn key_set<Id, K, S>(m: Map<Id, Node<Id, K, S>>, ids: Set<Id>) -> Set<K> {
    ids.map(|j: Id| m[j].key)
}

pub open spec fn ordered<A: Augment, Id>(
    m: Map<Id, Node<Id, A::Key, A::Summary>>,
    ids: Set<Id>,
) -> bool {
    strict_order::<A>(key_set(m, ids))
}

// Nodes outside `touched` are unchanged, and no node's key or own value changes.
pub open spec fn kept<Id, K, S>(
    m0: Map<Id, Node<Id, K, S>>,
    m1: Map<Id, Node<Id, K, S>>,
    touched: Set<Id>,
) -> bool {
    &&& m1.dom() == m0.dom()
    &&& forall|j: Id| m0.contains_key(j) && !touched.contains(j) ==> #[trigger] m1[j] == m0[j]
    &&& forall|j: Id|
        m0.contains_key(j) ==> (#[trigger] m1[j]).key == m0[j].key && m1[j].own == m0[j].own
}

pub open spec fn same_on<Id, K, S>(
    m0: Map<Id, Node<Id, K, S>>,
    m1: Map<Id, Node<Id, K, S>>,
    s: Set<Id>,
) -> bool {
    forall|j: Id| #[trigger] s.contains(j) ==> m1.contains_key(j) && m1[j] == m0[j]
}

// Node `i`, rewritten as `n`, may sit above its two children within `lo` and `hi`.
pub open spec fn joinable<A: Augment, Id>(
    m: Map<Id, Node<Id, A::Key, A::Summary>>,
    i: Id,
    n: Node<Id, A::Key, A::Summary>,
    lo: Option<A::Key>,
    hi: Option<A::Key>,
    keys: Set<A::Key>,
) -> bool {
    &&& m.contains_key(i)
    &&& m[i].key == n.key
    &&& m[i].own == n.own
    &&& strict_order::<A>(keys)
    &&& keys.contains(n.key)
    &&& bound_in(lo, keys)
    &&& bound_in(hi, keys)
    &&& within::<A>(n.key, lo, hi)
    &&& avl::<A, Id>(m, n.left, lo, Some(n.key))
    &&& avl::<A, Id>(m, n.right, Some(n.key), hi)
    &&& keyed(m, n.left, keys)
    &&& keyed(m, n.right, keys)
    &&& height_of(m, n.left) < 255
    &&& height_of(m, n.right) < 255
}

pub open spec fn rebuilt<A: Augment, Id>(
    m0: Map<Id, Node<Id, A::Key, A::Summary>>,
    m1: Map<Id, Node<Id, A::Key, A::Summary>>,
    i: Id,
    n: Node<Id, A::Key, A::Summary>,
    r: Id,
    lo: Option<A::Key>,
    hi: Option<A::Key>,
    keys: Set<A::Key>,
) -> bool {
    let touched = members(m0, n.left).union(members(m0, n.right)).insert(i);
    &&& avl::<A, Id>(m1, Some(r), lo, hi)
    &&& keyed(m1, Some(r), keys)
    &&& entries(m1, Some(r)) == entries(m0, n.left) + seq![i] + entries(m0, n.right)
    &&& members(m1, Some(r)) == touched
    &&& kept(m0, m1, touched)
}

pub open spec fn grown<A: Augment, Id>(
    m0: Map<Id, Node<Id, A::Key, A::Summary>>,
    m1: Map<Id, Node<Id, A::Key, A::Summary>>,
    x: Option<Id>,
    id: Id,
    r: Id,
    leftmost: bool,
    lo: Option<A::Key>,
    hi: Option<A::Key>,
    keys: Set<A::Key>,
) -> bool {
    let before = entries(m0, x);
    let after = entries(m1, Some(r));
    let touched = members(m0, x).insert(id);
    &&& avl::<A, Id>(m1, Some(r), lo, hi)
    &&& keyed(m1, Some(r), keys)
    &&& (height_of(m1, Some(r)) == height_of(m0, x) || height_of(m1, Some(r)) == height_of(m0, x)
        + 1)
    &&& members(m1, Some(r)) == touched
    &&& after.len() == before.len() + 1
    &&& (if leftmost {
        after[0] == id
    } else {
        before.len() > 0 && after[0] == before[0]
    })
    &&& kept(m0, m1, touched)
}

pub open spec fn shrunk<A: Augment, Id>(
    m0: Map<Id, Node<Id, A::Key, A::Summary>>,
    m1: Map<Id, Node<Id, A::Key, A::Summary>>,
    x: Option<Id>,
    id: Id,
    root: Option<Id>,
    leftmost: bool,
    first: Option<Id>,
    lo: Option<A::Key>,
    hi: Option<A::Key>,
    keys: Set<A::Key>,
) -> bool {
    let before = entries(m0, x);
    let after = entries(m1, root);
    &&& avl::<A, Id>(m1, root, lo, hi)
    &&& keyed(m1, root, keys)
    &&& (height_of(m1, root) == height_of(m0, x) || height_of(m1, root) + 1 == height_of(m0, x))
    &&& members(m1, root) == members(m0, x).remove(id)
    &&& after.len() + 1 == before.len()
    &&& (if leftmost {
        first == (if after.len() == 0 {
            None
        } else {
            Some(after[0])
        })
    } else {
        after.len() > 0 && after[0] == before[0]
    })
    &&& kept(m0, m1, members(m0, x))
}

pub open spec fn trimmed<A: Augment, Id>(
    m0: Map<Id, Node<Id, A::Key, A::Summary>>,
    m1: Map<Id, Node<Id, A::Key, A::Summary>>,
    x: Id,
    s: Id,
    rest: Option<Id>,
    lo: Option<A::Key>,
    hi: Option<A::Key>,
    keys: Set<A::Key>,
) -> bool {
    &&& members(m0, Some(x)).contains(s)
    &&& m0.contains_key(s)
    &&& keys.contains(m0[s].key)
    &&& within::<A>(m0[s].key, lo, hi)
    &&& entries(m0, Some(x)) == seq![s] + entries(m1, rest)
    &&& members(m1, rest) == members(m0, Some(x)).remove(s)
    &&& avl::<A, Id>(m1, rest, Some(m0[s].key), hi)
    &&& keyed(m1, rest, keys)
    &&& (height_of(m1, rest) == height_of(m0, Some(x)) || height_of(m1, rest) + 1 == height_of(
        m0,
        Some(x),
    ))
    &&& kept(m0, m1, members(m0, Some(x)))
}

pub open spec fn spread_on<A: Augment, Id>(
    m: Map<Id, Node<Id, A::Key, A::Summary>>,
    s: Set<Id>,
    query: A::Query,
) -> bool {
    forall|j: Id| #[trigger] s.contains(j) ==> A::spread(query, m[j].own)
}

pub open spec fn eligible<A: Augment, Id>(
    m: Map<Id, Node<Id, A::Key, A::Summary>>,
    query: A::Query,
) -> spec_fn(Id) -> bool {
    |j: Id| A::satisfies(query, m[j].own)
}

pub open spec fn above<A: Augment, Id>(
    m: Map<Id, Node<Id, A::Key, A::Summary>>,
    key: A::Key,
) -> spec_fn(Id) -> bool {
    |j: Id| A::below(key, m[j].key)
}

// Pick: the linear rule, the first entry in key order that satisfies the predicate.
pub open spec fn first_where<Id>(s: Seq<Id>, p: spec_fn(Id) -> bool) -> Option<Id>
    decreases s.len(),
{
    if s.len() == 0 {
        None
    } else if p(s[0]) {
        Some(s[0])
    } else {
        first_where(s.drop_first(), p)
    }
}

// The tree holds a balanced search tree and caches its first entry.
pub open spec fn valid<A: Augment, Id>(
    t: Tree<Id>,
    m: Map<Id, Node<Id, A::Key, A::Summary>>,
) -> bool {
    &&& avl::<A, Id>(m, t.spec_root(), None, None)
    &&& t.spec_first() == (if entries(m, t.spec_root()).len() == 0 {
        None
    } else {
        Some(entries(m, t.spec_root())[0])
    })
}

// The fewest entries a tree of height `h` can hold: fib(h + 2) - 1, so h <= 1.4405 log2(n + 2).
pub open spec fn min_size(h: nat) -> nat
    decreases h,
{
    if h == 0 {
        0
    } else if h == 1 {
        1
    } else {
        1 + min_size((h - 1) as nat) + min_size((h - 2) as nat)
    }
}

pub open spec fn fib(n: nat) -> nat
    decreases n,
{
    if n < 2 {
        n
    } else {
        fib((n - 1) as nat) + fib((n - 2) as nat)
    }
}

pub open spec fn pow2(n: nat) -> nat
    decreases n,
{
    if n == 0 {
        1
    } else {
        2 * pow2((n - 1) as nat)
    }
}

pub proof fn lemma_empty<A: Augment, Id>(t: Tree<Id>, m: Map<Id, Node<Id, A::Key, A::Summary>>)
    requires
        t.spec_root() is None,
        t.spec_first() is None,
    ensures
        valid::<A, Id>(t, m),
{
}

pub proof fn lemma_first_where_split<Id>(l: Seq<Id>, i: Id, r: Seq<Id>, p: spec_fn(Id) -> bool)
    ensures
        first_where(l + seq![i] + r, p) == match first_where(l, p) {
            Some(e) => Some(e),
            None => if p(i) {
                Some(i)
            } else {
                first_where(r, p)
            },
        },
    decreases l.len(),
{
    if l.len() == 0 {
        assert(l + seq![i] + r =~= seq![i] + r);
        assert((seq![i] + r).drop_first() =~= r);
    } else {
        assert((l + seq![i] + r)[0] == l[0]);
        assert((l + seq![i] + r).drop_first() =~= l.drop_first() + seq![i] + r);
        lemma_first_where_split(l.drop_first(), i, r, p);
    }
}

pub proof fn lemma_first_where_none<Id>(s: Seq<Id>, p: spec_fn(Id) -> bool)
    requires
        forall|k: int| 0 <= k < s.len() ==> !p(#[trigger] s[k]),
    ensures
        first_where(s, p) == None::<Id>,
    decreases s.len(),
{
    if s.len() > 0 {
        assert(!p(s[0]));
        assert forall|k: int| 0 <= k < s.drop_first().len() implies !p(
            #[trigger] s.drop_first()[k],
        ) by {
            assert(s.drop_first()[k] == s[k + 1]);
        }
        lemma_first_where_none(s.drop_first(), p);
    }
}

pub proof fn lemma_present<A: Augment, Id>(
    m: Map<Id, Node<Id, A::Key, A::Summary>>,
    x: Option<Id>,
    lo: Option<A::Key>,
    hi: Option<A::Key>,
)
    requires
        avl::<A, Id>(m, x, lo, hi),
    ensures
        present(m, x),
{
}

pub proof fn lemma_members<A: Augment, Id>(
    m: Map<Id, Node<Id, A::Key, A::Summary>>,
    x: Option<Id>,
    lo: Option<A::Key>,
    hi: Option<A::Key>,
)
    requires
        avl::<A, Id>(m, x, lo, hi),
    ensures
        forall|j: Id| #[trigger] members(m, x).contains(j) ==> m.contains_key(j) && m[j].height > 0,
        forall|k: int|
            0 <= k < entries(m, x).len() ==> members(m, x).contains(#[trigger] entries(m, x)[k]),
        (entries(m, x).len() == 0) == (x is None),
    decreases height_of(m, x),
{
    if let Some(i) = x {
        let n = m[i];
        assert(avl::<A, Id>(m, n.left, lo, Some(n.key)));
        assert(avl::<A, Id>(m, n.right, Some(n.key), hi));
        lemma_members::<A, Id>(m, n.left, lo, Some(n.key));
        lemma_members::<A, Id>(m, n.right, Some(n.key), hi);
        let el = entries(m, n.left);
        let er = entries(m, n.right);
        assert(entries(m, x) == el + seq![i] + er);
        assert(members(m, x) == members(m, n.left).union(members(m, n.right)).insert(i));
        assert forall|k: int| 0 <= k < entries(m, x).len() implies members(m, x).contains(
            #[trigger] entries(m, x)[k],
        ) by {
            if k < el.len() {
                assert(entries(m, x)[k] == el[k]);
                assert(members(m, n.left).contains(el[k]));
            } else if k == el.len() {
                assert(entries(m, x)[k] == i);
            } else {
                assert(entries(m, x)[k] == er[k - el.len() - 1]);
                assert(members(m, n.right).contains(er[k - el.len() - 1]));
            }
        }
    }
}

pub proof fn lemma_bounded<A: Augment, Id>(
    m: Map<Id, Node<Id, A::Key, A::Summary>>,
    x: Option<Id>,
    lo: Option<A::Key>,
    hi: Option<A::Key>,
    keys: Set<A::Key>,
)
    requires
        avl::<A, Id>(m, x, lo, hi),
        strict_order::<A>(keys),
        keyed(m, x, keys),
        bound_in(lo, keys),
        bound_in(hi, keys),
    ensures
        forall|j: Id| #[trigger] members(m, x).contains(j) ==> within::<A>(m[j].key, lo, hi),
    decreases height_of(m, x),
{
    if let Some(i) = x {
        let n = m[i];
        let k = n.key;
        assert(avl::<A, Id>(m, n.left, lo, Some(k)));
        assert(avl::<A, Id>(m, n.right, Some(k), hi));
        assert(members(m, x) == members(m, n.left).union(members(m, n.right)).insert(i));
        assert(members(m, x).contains(i));
        assert(keys.contains(k));
        assert forall|j: Id| #[trigger] members(m, n.left).contains(j) implies keys.contains(
            m[j].key,
        ) by {
            assert(members(m, x).contains(j));
        }
        assert forall|j: Id| #[trigger] members(m, n.right).contains(j) implies keys.contains(
            m[j].key,
        ) by {
            assert(members(m, x).contains(j));
        }
        lemma_bounded::<A, Id>(m, n.left, lo, Some(k), keys);
        lemma_bounded::<A, Id>(m, n.right, Some(k), hi, keys);
        assert forall|j: Id| #[trigger] members(m, x).contains(j) implies within::<A>(
            m[j].key,
            lo,
            hi,
        ) by {
            let kj = m[j].key;
            assert(keys.contains(kj));
            if members(m, n.left).contains(j) {
                if let Some(h) = hi {
                    assert(A::below(kj, k) && A::below(k, h));
                }
            } else if members(m, n.right).contains(j) {
                if let Some(l) = lo {
                    assert(A::below(l, k) && A::below(k, kj));
                }
            } else {
                assert(j == i);
            }
        }
    }
}

pub proof fn lemma_node<A: Augment, Id>(
    m: Map<Id, Node<Id, A::Key, A::Summary>>,
    i: Id,
    lo: Option<A::Key>,
    hi: Option<A::Key>,
    keys: Set<A::Key>,
)
    requires
        avl::<A, Id>(m, Some(i), lo, hi),
        strict_order::<A>(keys),
        keyed(m, Some(i), keys),
        bound_in(lo, keys),
        bound_in(hi, keys),
    ensures
        joinable::<A, Id>(m, i, m[i], lo, hi, keys),
        members(m, Some(i)) == members(m, m[i].left).union(members(m, m[i].right)).insert(i),
        entries(m, Some(i)) == entries(m, m[i].left) + seq![i] + entries(m, m[i].right),
        height_of(m, Some(i)) == 1 + higher(height_of(m, m[i].left), height_of(m, m[i].right)),
        balanced(height_of(m, m[i].left), height_of(m, m[i].right)),
        m[i].summary == summarize::<A>(
            summary_of(m, m[i].left),
            m[i].own,
            summary_of(m, m[i].right),
        ),
        entries(m, Some(i)).len() > 0,
{
    let n = m[i];
    assert(avl::<A, Id>(m, n.left, lo, Some(n.key)));
    assert(avl::<A, Id>(m, n.right, Some(n.key), hi));
    assert(members(m, Some(i)) == members(m, n.left).union(members(m, n.right)).insert(i));
    assert(entries(m, Some(i)) == entries(m, n.left) + seq![i] + entries(m, n.right));
    assert(members(m, Some(i)).contains(i));
    assert(keys.contains(n.key));
    assert forall|j: Id| #[trigger] members(m, n.left).contains(j) implies keys.contains(
        m[j].key,
    ) by {
        assert(members(m, Some(i)).contains(j));
    }
    assert forall|j: Id| #[trigger] members(m, n.right).contains(j) implies keys.contains(
        m[j].key,
    ) by {
        assert(members(m, Some(i)).contains(j));
    }
    assert(n.height <= 255);
}

// Within a joinable node the two subtrees and the node itself are disjoint and ordered.
pub proof fn lemma_apart<A: Augment, Id>(
    m: Map<Id, Node<Id, A::Key, A::Summary>>,
    i: Id,
    n: Node<Id, A::Key, A::Summary>,
    lo: Option<A::Key>,
    hi: Option<A::Key>,
    keys: Set<A::Key>,
)
    requires
        joinable::<A, Id>(m, i, n, lo, hi, keys),
    ensures
        !members(m, n.left).contains(i),
        !members(m, n.right).contains(i),
        forall|j: Id| #[trigger]
            members(m, n.left).contains(j) ==> m.contains_key(j) && keys.contains(m[j].key)
                && A::below(m[j].key, n.key) && within::<A>(m[j].key, lo, hi) && !members(
                m,
                n.right,
            ).contains(j),
        forall|j: Id| #[trigger]
            members(m, n.right).contains(j) ==> m.contains_key(j) && keys.contains(m[j].key)
                && A::below(n.key, m[j].key) && within::<A>(m[j].key, lo, hi),
{
    let k = n.key;
    lemma_members::<A, Id>(m, n.left, lo, Some(k));
    lemma_members::<A, Id>(m, n.right, Some(k), hi);
    lemma_bounded::<A, Id>(m, n.left, lo, Some(k), keys);
    lemma_bounded::<A, Id>(m, n.right, Some(k), hi, keys);
    assert(!A::below(k, k));
    assert forall|j: Id| #[trigger] members(m, n.right).contains(j) implies m.contains_key(j)
        && keys.contains(m[j].key) && A::below(k, m[j].key) && within::<A>(m[j].key, lo, hi) by {
        let kj = m[j].key;
        if let Some(l) = lo {
            assert(A::below(l, k) && A::below(k, kj));
        }
    }
    assert forall|j: Id| #[trigger] members(m, n.left).contains(j) implies m.contains_key(j)
        && keys.contains(m[j].key) && A::below(m[j].key, k) && within::<A>(m[j].key, lo, hi)
        && !members(m, n.right).contains(j) by {
        let kj = m[j].key;
        if let Some(h) = hi {
            assert(A::below(kj, k) && A::below(k, h));
        }
        if members(m, n.right).contains(j) {
            assert(A::below(kj, k) && A::below(k, kj));
            assert(A::below(kj, kj));
        }
    }
    if members(m, n.left).contains(i) {
        assert(A::below(m[i].key, k));
    }
    if members(m, n.right).contains(i) {
        assert(A::below(k, m[i].key));
    }
}

// Pick: under the tree invariant and a strict order, entries run in strictly increasing key order,
// so the first eligible entry has the earliest key of all eligible entries.
pub proof fn lemma_sorted<A: Augment, Id>(t: Tree<Id>, m: Map<Id, Node<Id, A::Key, A::Summary>>)
    requires
        valid::<A, Id>(t, m),
        ordered::<A, Id>(m, members(m, t.spec_root())),
    ensures
        forall|a: int, b: int|
            #![trigger entries(m, t.spec_root())[a], entries(m, t.spec_root())[b]]
            0 <= a < b < entries(m, t.spec_root()).len() ==> A::below(
                m[entries(m, t.spec_root())[a]].key,
                m[entries(m, t.spec_root())[b]].key,
            ),
{
    let ids = members(m, t.spec_root());
    lemma_keyed(m, t.spec_root(), ids);
    lemma_sorted_at::<A, Id>(m, t.spec_root(), None, None, key_set(m, ids));
}

pub proof fn lemma_sorted_at<A: Augment, Id>(
    m: Map<Id, Node<Id, A::Key, A::Summary>>,
    x: Option<Id>,
    lo: Option<A::Key>,
    hi: Option<A::Key>,
    keys: Set<A::Key>,
)
    requires
        avl::<A, Id>(m, x, lo, hi),
        strict_order::<A>(keys),
        keyed(m, x, keys),
        bound_in(lo, keys),
        bound_in(hi, keys),
    ensures
        forall|a: int, b: int|
            #![trigger entries(m, x)[a], entries(m, x)[b]]
            0 <= a < b < entries(m, x).len() ==> A::below(
                m[entries(m, x)[a]].key,
                m[entries(m, x)[b]].key,
            ),
    decreases height_of(m, x),
{
    if let Some(i) = x {
        let n = m[i];
        lemma_node::<A, Id>(m, i, lo, hi, keys);
        lemma_apart::<A, Id>(m, i, n, lo, hi, keys);
        lemma_members::<A, Id>(m, n.left, lo, Some(n.key));
        lemma_members::<A, Id>(m, n.right, Some(n.key), hi);
        lemma_sorted_at::<A, Id>(m, n.left, lo, Some(n.key), keys);
        lemma_sorted_at::<A, Id>(m, n.right, Some(n.key), hi, keys);
        let el = entries(m, n.left);
        let er = entries(m, n.right);
        let e = entries(m, x);
        assert(e == el + seq![i] + er);
        assert forall|a: int, b: int|
            #![trigger e[a], e[b]]
            0 <= a < b < e.len() implies A::below(m[e[a]].key, m[e[b]].key) by {
            let s = el.len() as int;
            if b < s {
                assert(e[a] == el[a] && e[b] == el[b]);
            } else if a > s {
                assert(e[a] == er[a - s - 1] && e[b] == er[b - s - 1]);
            } else if a == s {
                assert(e[a] == i);
                assert(e[b] == er[b - s - 1]);
                assert(members(m, n.right).contains(er[b - s - 1]));
            } else if b == s {
                assert(e[a] == el[a]);
                assert(e[b] == i);
                assert(members(m, n.left).contains(el[a]));
            } else {
                assert(e[a] == el[a]);
                assert(e[b] == er[b - s - 1]);
                assert(members(m, n.left).contains(el[a]));
                assert(members(m, n.right).contains(er[b - s - 1]));
                assert(A::below(m[e[a]].key, n.key) && A::below(n.key, m[e[b]].key));
            }
        }
    }
}

pub proof fn lemma_frame<A: Augment, Id>(
    m0: Map<Id, Node<Id, A::Key, A::Summary>>,
    m1: Map<Id, Node<Id, A::Key, A::Summary>>,
    x: Option<Id>,
    lo: Option<A::Key>,
    hi: Option<A::Key>,
)
    requires
        avl::<A, Id>(m0, x, lo, hi),
        same_on(m0, m1, members(m0, x)),
    ensures
        avl::<A, Id>(m1, x, lo, hi),
        members(m1, x) == members(m0, x),
        entries(m1, x) == entries(m0, x),
        height_of(m1, x) == height_of(m0, x),
        summary_of(m1, x) == summary_of(m0, x),
    decreases height_of(m0, x),
{
    if let Some(i) = x {
        let n = m0[i];
        assert(avl::<A, Id>(m0, n.left, lo, Some(n.key)));
        assert(avl::<A, Id>(m0, n.right, Some(n.key), hi));
        assert(members(m0, x) == members(m0, n.left).union(members(m0, n.right)).insert(i));
        assert(members(m0, x).contains(i));
        assert(m1[i] == n);
        assert forall|j: Id| #[trigger] members(m0, n.left).contains(j) implies m1.contains_key(j)
            && m1[j] == m0[j] by {
            assert(members(m0, x).contains(j));
        }
        assert forall|j: Id| #[trigger] members(m0, n.right).contains(j) implies m1.contains_key(
            j,
        ) && m1[j] == m0[j] by {
            assert(members(m0, x).contains(j));
        }
        lemma_frame::<A, Id>(m0, m1, n.left, lo, Some(n.key));
        lemma_frame::<A, Id>(m0, m1, n.right, Some(n.key), hi);
        assert(members(m1, x) == members(m1, n.left).union(members(m1, n.right)).insert(i));
        assert(entries(m1, x) == entries(m1, n.left) + seq![i] + entries(m1, n.right));
    }
}

pub proof fn lemma_untouched<A: Augment, Id>(
    m0: Map<Id, Node<Id, A::Key, A::Summary>>,
    m1: Map<Id, Node<Id, A::Key, A::Summary>>,
    x: Option<Id>,
    lo: Option<A::Key>,
    hi: Option<A::Key>,
    touched: Set<Id>,
    keys: Set<A::Key>,
)
    requires
        avl::<A, Id>(m0, x, lo, hi),
        keyed(m0, x, keys),
        kept(m0, m1, touched),
        forall|j: Id| #[trigger] members(m0, x).contains(j) ==> !touched.contains(j),
    ensures
        avl::<A, Id>(m1, x, lo, hi),
        keyed(m1, x, keys),
        members(m1, x) == members(m0, x),
        entries(m1, x) == entries(m0, x),
        height_of(m1, x) == height_of(m0, x),
        summary_of(m1, x) == summary_of(m0, x),
{
    lemma_members::<A, Id>(m0, x, lo, hi);
    assert forall|j: Id| #[trigger] members(m0, x).contains(j) implies m1.contains_key(j)
        && m1[j] == m0[j] by {
        assert(m0.contains_key(j));
        assert(!touched.contains(j));
        assert(m1[j] == m0[j]);
        assert(m1.dom().contains(j));
    }
    lemma_frame::<A, Id>(m0, m1, x, lo, hi);
    assert forall|j: Id| #[trigger] members(m1, x).contains(j) implies keys.contains(m1[j].key) by {
        assert(members(m0, x).contains(j));
    }
}

pub proof fn lemma_set_kept<Id, K, S>(
    m0: Map<Id, Node<Id, K, S>>,
    i: Id,
    node: Node<Id, K, S>,
    touched: Set<Id>,
)
    requires
        m0.contains_key(i),
        touched.contains(i),
        node.key == m0[i].key,
        node.own == m0[i].own,
    ensures
        kept(m0, m0.insert(i, node), touched),
{
    let m1 = m0.insert(i, node);
    assert(m1.dom() =~= m0.dom());
    assert forall|j: Id| m0.contains_key(j) && !touched.contains(j) implies #[trigger] m1[j]
        == m0[j] by {
        assert(j != i);
    }
    assert forall|j: Id| m0.contains_key(j) implies (#[trigger] m1[j]).key == m0[j].key
        && m1[j].own == m0[j].own by {
        if j != i {
            assert(m1[j] == m0[j]);
        }
    }
}

pub proof fn lemma_kept_chain<Id, K, S>(
    m0: Map<Id, Node<Id, K, S>>,
    m1: Map<Id, Node<Id, K, S>>,
    m2: Map<Id, Node<Id, K, S>>,
    touched: Set<Id>,
)
    requires
        kept(m0, m1, touched),
        kept(m1, m2, touched),
    ensures
        kept(m0, m2, touched),
{
    assert forall|j: Id| m0.contains_key(j) && !touched.contains(j) implies #[trigger] m2[j]
        == m0[j] by {
        assert(m1[j] == m0[j]);
        assert(m1.dom().contains(j));
        assert(m2[j] == m1[j]);
    }
    assert forall|j: Id| m0.contains_key(j) implies (#[trigger] m2[j]).key == m0[j].key
        && m2[j].own == m0[j].own by {
        assert(m1[j].key == m0[j].key);
        assert(m1.dom().contains(j));
        assert(m2[j].key == m1[j].key);
    }
}

pub proof fn lemma_kept_wider<Id, K, S>(
    m0: Map<Id, Node<Id, K, S>>,
    m1: Map<Id, Node<Id, K, S>>,
    small: Set<Id>,
    large: Set<Id>,
)
    requires
        kept(m0, m1, small),
        small.subset_of(large),
    ensures
        kept(m0, m1, large),
{
    assert forall|j: Id| m0.contains_key(j) && !large.contains(j) implies #[trigger] m1[j]
        == m0[j] by {
        assert(!small.contains(j));
    }
}

pub proof fn lemma_widen_hi<A: Augment, Id>(
    m: Map<Id, Node<Id, A::Key, A::Summary>>,
    x: Option<Id>,
    lo: Option<A::Key>,
    a: A::Key,
    b: Option<A::Key>,
    keys: Set<A::Key>,
)
    requires
        avl::<A, Id>(m, x, lo, Some(a)),
        strict_order::<A>(keys),
        keyed(m, x, keys),
        keys.contains(a),
        bound_in(b, keys),
        match b {
            Some(bb) => A::below(a, bb),
            None => true,
        },
    ensures
        avl::<A, Id>(m, x, lo, b),
    decreases height_of(m, x),
{
    if let Some(i) = x {
        let n = m[i];
        assert(avl::<A, Id>(m, n.left, lo, Some(n.key)));
        assert(avl::<A, Id>(m, n.right, Some(n.key), Some(a)));
        assert(members(m, x) == members(m, n.left).union(members(m, n.right)).insert(i));
        assert(members(m, x).contains(i));
        assert forall|j: Id| #[trigger] members(m, n.right).contains(j) implies keys.contains(
            m[j].key,
        ) by {
            assert(members(m, x).contains(j));
        }
        lemma_widen_hi::<A, Id>(m, n.right, Some(n.key), a, b, keys);
        if let Some(bb) = b {
            assert(A::below(n.key, a) && A::below(a, bb));
        }
    }
}

pub proof fn lemma_widen_lo<A: Augment, Id>(
    m: Map<Id, Node<Id, A::Key, A::Summary>>,
    x: Option<Id>,
    a: A::Key,
    hi: Option<A::Key>,
    b: Option<A::Key>,
    keys: Set<A::Key>,
)
    requires
        avl::<A, Id>(m, x, Some(a), hi),
        strict_order::<A>(keys),
        keyed(m, x, keys),
        keys.contains(a),
        bound_in(b, keys),
        match b {
            Some(bb) => A::below(bb, a),
            None => true,
        },
    ensures
        avl::<A, Id>(m, x, b, hi),
    decreases height_of(m, x),
{
    if let Some(i) = x {
        let n = m[i];
        assert(avl::<A, Id>(m, n.left, Some(a), Some(n.key)));
        assert(avl::<A, Id>(m, n.right, Some(n.key), hi));
        assert(members(m, x) == members(m, n.left).union(members(m, n.right)).insert(i));
        assert(members(m, x).contains(i));
        assert forall|j: Id| #[trigger] members(m, n.left).contains(j) implies keys.contains(
            m[j].key,
        ) by {
            assert(members(m, x).contains(j));
        }
        lemma_widen_lo::<A, Id>(m, n.left, a, Some(n.key), b, keys);
        if let Some(bb) = b {
            assert(A::below(bb, a) && A::below(a, n.key));
        }
    }
}

pub proof fn lemma_leaf<A: Augment, Id>(
    m: Map<Id, Node<Id, A::Key, A::Summary>>,
    r: Id,
    lo: Option<A::Key>,
    hi: Option<A::Key>,
)
    requires
        avl::<A, Id>(m, Some(r), lo, hi),
        height_of(m, Some(r)) <= 1,
    ensures
        entries(m, Some(r)) == seq![r],
{
    let n = m[r];
    assert(avl::<A, Id>(m, n.left, lo, Some(n.key)));
    assert(avl::<A, Id>(m, n.right, Some(n.key), hi));
    assert(height_of(m, n.left) == 0 && height_of(m, n.right) == 0);
    if let Some(c) = n.left {
        assert(m[c].height as nat >= 1);
    }
    if let Some(c) = n.right {
        assert(m[c].height as nat >= 1);
    }
    assert(n.left is None && n.right is None);
    reveal_with_fuel(entries, 2);
    assert(entries(m, Some(r)) =~= seq![r]);
}

pub proof fn lemma_spread_children<A: Augment, Id>(
    m: Map<Id, Node<Id, A::Key, A::Summary>>,
    i: Id,
    lo: Option<A::Key>,
    hi: Option<A::Key>,
    query: A::Query,
)
    requires
        avl::<A, Id>(m, Some(i), lo, hi),
        spread_on::<A, Id>(m, members(m, Some(i)), query),
    ensures
        spread_on::<A, Id>(m, members(m, m[i].left), query),
        spread_on::<A, Id>(m, members(m, m[i].right), query),
        A::spread(query, m[i].own),
{
    let n = m[i];
    assert(members(m, Some(i)) == members(m, n.left).union(members(m, n.right)).insert(i));
    assert(members(m, Some(i)).contains(i));
    assert forall|j: Id| #[trigger] members(m, n.left).contains(j) implies A::spread(
        query,
        m[j].own,
    ) by {
        assert(members(m, Some(i)).contains(j));
    }
    assert forall|j: Id| #[trigger] members(m, n.right).contains(j) implies A::spread(
        query,
        m[j].own,
    ) by {
        assert(members(m, Some(i)).contains(j));
    }
}

// Pick: a subtree's summary satisfies the query exactly when one of its entries does.
pub proof fn lemma_summary<A: Augment, Id>(
    m: Map<Id, Node<Id, A::Key, A::Summary>>,
    x: Option<Id>,
    lo: Option<A::Key>,
    hi: Option<A::Key>,
    query: A::Query,
)
    requires
        avl::<A, Id>(m, x, lo, hi),
        spread_on::<A, Id>(m, members(m, x), query),
    ensures
        match x {
            Some(i) => A::spread(query, m[i].summary) && A::satisfies(query, m[i].summary) == (
            first_where(entries(m, x), eligible::<A, Id>(m, query)) is Some),
            None => first_where(entries(m, x), eligible::<A, Id>(m, query)) is None,
        },
    decreases height_of(m, x),
{
    if let Some(i) = x {
        let n = m[i];
        let p = eligible::<A, Id>(m, query);
        assert(avl::<A, Id>(m, n.left, lo, Some(n.key)));
        assert(avl::<A, Id>(m, n.right, Some(n.key), hi));
        lemma_spread_children::<A, Id>(m, i, lo, hi, query);
        lemma_summary::<A, Id>(m, n.left, lo, Some(n.key), query);
        lemma_summary::<A, Id>(m, n.right, Some(n.key), hi, query);
        assert(entries(m, x) == entries(m, n.left) + seq![i] + entries(m, n.right));
        lemma_first_where_split(entries(m, n.left), i, entries(m, n.right), p);
        assert(p(i) == A::satisfies(query, n.own));
        let with_left = match n.left {
            Some(l) => A::join(m[l].summary, n.own),
            None => n.own,
        };
        if let Some(l) = n.left {
            A::lemma_monotone(query, m[l].summary, n.own);
        }
        assert(A::spread(query, with_left));
        assert(A::satisfies(query, with_left) == ((first_where(entries(m, n.left), p) is Some)
            || A::satisfies(query, n.own)));
        if let Some(r) = n.right {
            A::lemma_monotone(query, with_left, m[r].summary);
        }
        assert(n.summary == match n.right {
            Some(r) => A::join(with_left, m[r].summary),
            None => with_left,
        });
    }
}

pub proof fn lemma_key_set<Id, K, S>(m: Map<Id, Node<Id, K, S>>, ids: Set<Id>, j: Id)
    requires
        ids.contains(j),
    ensures
        key_set(m, ids).contains(m[j].key),
{
    ids.lemma_map_contains(|id: Id| m[id].key, m[j].key);
    assert(ids.contains(j) && m[j].key == m[j].key);
}

pub proof fn lemma_keyed<Id, K, S>(m: Map<Id, Node<Id, K, S>>, x: Option<Id>, ids: Set<Id>)
    requires
        members(m, x).subset_of(ids),
    ensures
        keyed(m, x, key_set(m, ids)),
{
    assert forall|j: Id| #[trigger] members(m, x).contains(j) implies key_set(m, ids).contains(
        m[j].key,
    ) by {
        lemma_key_set(m, ids, j);
    }
}

pub proof fn lemma_min_size_grows(a: nat, b: nat)
    requires
        a <= b,
    ensures
        min_size(a) <= min_size(b),
    decreases b,
{
    if a < b {
        lemma_min_size_grows(a, (b - 1) as nat);
        if b >= 2 {
            assert(min_size(b) == 1 + min_size((b - 1) as nat) + min_size((b - 2) as nat));
        }
    }
}

pub proof fn lemma_min_size_fib(h: nat)
    ensures
        min_size(h) + 1 == fib(h + 2),
    decreases h,
{
    if h >= 2 {
        lemma_min_size_fib((h - 1) as nat);
        lemma_min_size_fib((h - 2) as nat);
    } else {
        reveal_with_fuel(fib, 3);
        assert(fib(2) == 1);
        assert(fib(3) == 2);
    }
}

pub proof fn lemma_pow2_grows(a: nat, b: nat)
    requires
        a <= b,
    ensures
        pow2(a) <= pow2(b),
    decreases b,
{
    if a < b {
        lemma_pow2_grows(a, (b - 1) as nat);
    }
}

pub proof fn lemma_min_size_pow2(h: nat)
    ensures
        min_size(h) + 1 >= pow2(h / 2),
    decreases h,
{
    if h >= 2 {
        lemma_min_size_pow2((h - 2) as nat);
        lemma_min_size_grows((h - 2) as nat, (h - 1) as nat);
        assert(((h - 2) as nat) / 2 + 1 == h / 2);
        assert(pow2(h / 2) == 2 * pow2(((h - 2) as nat) / 2));
    } else {
        assert(h / 2 == 0);
    }
}

pub proof fn lemma_size<A: Augment, Id>(
    m: Map<Id, Node<Id, A::Key, A::Summary>>,
    x: Option<Id>,
    lo: Option<A::Key>,
    hi: Option<A::Key>,
)
    requires
        avl::<A, Id>(m, x, lo, hi),
    ensures
        entries(m, x).len() >= min_size(height_of(m, x)),
    decreases height_of(m, x),
{
    if let Some(i) = x {
        let n = m[i];
        let h = height_of(m, x);
        let hl = height_of(m, n.left);
        let hr = height_of(m, n.right);
        assert(avl::<A, Id>(m, n.left, lo, Some(n.key)));
        assert(avl::<A, Id>(m, n.right, Some(n.key), hi));
        lemma_size::<A, Id>(m, n.left, lo, Some(n.key));
        lemma_size::<A, Id>(m, n.right, Some(n.key), hi);
        assert(entries(m, x) == entries(m, n.left) + seq![i] + entries(m, n.right));
        if h >= 2 {
            lemma_min_size_grows((h - 2) as nat, hl);
            lemma_min_size_grows((h - 2) as nat, hr);
            assert(min_size(h) == 1 + min_size((h - 1) as nat) + min_size((h - 2) as nat));
        }
    }
}

// Search, Balance: a tree of fewer than 2^64 entries is at most 129 high.
pub proof fn lemma_height_fits<A: Augment, Id>(
    m: Map<Id, Node<Id, A::Key, A::Summary>>,
    x: Option<Id>,
    lo: Option<A::Key>,
    hi: Option<A::Key>,
)
    requires
        avl::<A, Id>(m, x, lo, hi),
        entries(m, x).len() <= u64::MAX,
    ensures
        height_of(m, x) <= 129,
{
    lemma_size::<A, Id>(m, x, lo, hi);
    let h = height_of(m, x);
    if h > 129 {
        lemma_min_size_pow2(h);
        lemma_pow2_grows(65, h / 2);
        assert(pow2(64) == u64::MAX + 1) by (compute);
        assert(pow2(65) == 2 * pow2(64));
    }
}

} // verus!
