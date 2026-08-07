//! Fixed-capacity price-time-priority limit order book for one instrument.
//!
//! Layout: orders live in a preallocated arena, intrusively linked into a FIFO
//! queue per price level. Prices are integer ticks indexing a flat level array,
//! with an occupancy bitmap per side so "best price" is a word scan, not a tree
//! walk. Order ids encode (epoch, slot), so cancel is O(1) with no hash map.
//! No allocation on the hot path.

use std::fmt;

pub type Price = u32; // price in ticks, valid range 0..max_price
pub type Qty = u64;

const NIL: u32 = u32::MAX;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Side {
    Bid = 0,
    Ask = 1,
}

impl Side {
    pub fn opposite(self) -> Side {
        match self {
            Side::Bid => Side::Ask,
            Side::Ask => Side::Bid,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Reject {
    ZeroQty,
    PriceOutOfRange,
    BookFull,
    UnknownOrder,
}

/// Handle to a resting order. Stale handles (filled/cancelled) never alias a
/// later order: freeing a slot bumps its epoch.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash, PartialOrd, Ord)]
pub struct OrderId(u64);

impl OrderId {
    fn new(slot: u32, epoch: u32) -> Self {
        OrderId((epoch as u64) << 32 | slot as u64)
    }
    fn slot(self) -> u32 {
        self.0 as u32
    }
    fn epoch(self) -> u32 {
        (self.0 >> 32) as u32
    }
}

impl fmt::Display for OrderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{}", self.slot())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Fill {
    pub maker: OrderId,
    pub taker: OrderId,
    pub price: Price,
    pub qty: Qty,
}

#[derive(Clone, Copy)]
struct Node {
    epoch: u32,
    price: Price,
    qty: Qty,
    side: Side,
    prev: u32,
    next: u32,
    live: bool,
}

const EMPTY_NODE: Node = Node {
    epoch: 0,
    price: 0,
    qty: 0,
    side: Side::Bid,
    prev: NIL,
    next: NIL,
    live: false,
};

#[derive(Clone, Copy)]
struct Level {
    head: u32,
    tail: u32,
    qty: Qty,
}

const EMPTY_LEVEL: Level = Level {
    head: NIL,
    tail: NIL,
    qty: 0,
};

pub struct OrderBook {
    nodes: Vec<Node>,
    free: u32,
    resting: u32,
    max_price: Price,
    levels: [Vec<Level>; 2],
    occ: [Vec<u64>; 2], // bit set iff that side has resting qty at that price
}

impl OrderBook {
    /// Prices are ticks in `0..max_price`; at most `capacity` orders rest at once.
    pub fn new(max_price: Price, capacity: u32) -> Self {
        let mut nodes = vec![EMPTY_NODE; capacity as usize];
        for i in 0..capacity {
            nodes[i as usize].next = if i + 1 == capacity { NIL } else { i + 1 };
        }
        let words = (max_price as usize).div_ceil(64);
        let levels = vec![EMPTY_LEVEL; max_price as usize];
        OrderBook {
            nodes,
            free: if capacity == 0 { NIL } else { 0 },
            resting: 0,
            max_price,
            levels: [levels.clone(), levels],
            occ: [vec![0; words], vec![0; words]],
        }
    }

    /// Match `qty` against the far side down to `price`, rest the remainder.
    /// Fills are appended to `fills` (reuse the buffer to stay allocation-free).
    pub fn submit(
        &mut self,
        side: Side,
        price: Price,
        qty: Qty,
        fills: &mut Vec<Fill>,
    ) -> Result<OrderId, Reject> {
        if qty == 0 {
            return Err(Reject::ZeroQty);
        }
        if price >= self.max_price {
            return Err(Reject::PriceOutOfRange);
        }
        // Reserve the slot up front so capacity is enforced before any fill.
        let slot = self.alloc().ok_or(Reject::BookFull)?;
        let taker = OrderId::new(slot, self.nodes[slot as usize].epoch);

        let opp = side.opposite();
        let mut left = qty;
        while left > 0 {
            let Some(p) = self.best(opp) else { break };
            let crosses = match side {
                Side::Bid => p <= price,
                Side::Ask => p >= price,
            };
            if !crosses {
                break;
            }
            left = self.take_level(opp, p, left, taker, fills);
        }

        if left == 0 {
            self.free_slot(slot);
        } else {
            let n = &mut self.nodes[slot as usize];
            n.price = price;
            n.qty = left;
            n.side = side;
            self.link(side, price, slot);
        }
        Ok(taker)
    }

    /// Remove a resting order. Returns the quantity that was still open.
    pub fn cancel(&mut self, id: OrderId) -> Result<Qty, Reject> {
        let n = *self
            .nodes
            .get(id.slot() as usize)
            .ok_or(Reject::UnknownOrder)?;
        if !n.live || n.epoch != id.epoch() {
            return Err(Reject::UnknownOrder);
        }
        self.unlink(n.side, n.price, id.slot());
        self.free_slot(id.slot());
        Ok(n.qty)
    }

    pub fn best_bid(&self) -> Option<(Price, Qty)> {
        self.top(Side::Bid)
    }

    pub fn best_ask(&self) -> Option<(Price, Qty)> {
        self.top(Side::Ask)
    }

    /// Aggregated levels, best price first.
    pub fn levels(&self, side: Side, depth: usize) -> Vec<(Price, Qty)> {
        let s = side as usize;
        let mut out = Vec::with_capacity(depth);
        let mut cur = self.best(side);
        while let Some(p) = cur {
            if out.len() == depth {
                break;
            }
            out.push((p, self.levels[s][p as usize].qty));
            cur = self.next_level(side, p);
        }
        out
    }

    /// Number of resting orders.
    pub fn len(&self) -> usize {
        self.resting as usize
    }

    pub fn is_empty(&self) -> bool {
        self.resting == 0
    }

    pub fn capacity(&self) -> usize {
        self.nodes.len()
    }

    // --- matching -----------------------------------------------------------

    /// Consume up to `left` from one price level, oldest order first.
    fn take_level(
        &mut self,
        side: Side,
        price: Price,
        mut left: Qty,
        taker: OrderId,
        fills: &mut Vec<Fill>,
    ) -> Qty {
        let s = side as usize;
        while left > 0 {
            let head = self.levels[s][price as usize].head;
            if head == NIL {
                break;
            }
            let (maker, traded) = {
                let n = &mut self.nodes[head as usize];
                let traded = left.min(n.qty);
                n.qty -= traded;
                (OrderId::new(head, n.epoch), traded)
            };
            left -= traded;
            self.levels[s][price as usize].qty -= traded;
            fills.push(Fill {
                maker,
                taker,
                price,
                qty: traded,
            });
            if self.nodes[head as usize].qty == 0 {
                self.unlink(side, price, head);
                self.free_slot(head);
            }
        }
        left
    }

    // --- level bookkeeping --------------------------------------------------

    fn link(&mut self, side: Side, price: Price, slot: u32) {
        let s = side as usize;
        let qty = self.nodes[slot as usize].qty;
        let lvl = &mut self.levels[s][price as usize];
        let tail = lvl.tail;
        lvl.tail = slot;
        lvl.qty += qty;
        if tail == NIL {
            lvl.head = slot;
        } else {
            self.nodes[tail as usize].next = slot;
        }
        let n = &mut self.nodes[slot as usize];
        n.prev = tail;
        n.next = NIL;
        self.occ[s][(price / 64) as usize] |= 1u64 << (price % 64);
    }

    fn unlink(&mut self, side: Side, price: Price, slot: u32) {
        let s = side as usize;
        let (prev, next, qty) = {
            let n = &self.nodes[slot as usize];
            (n.prev, n.next, n.qty)
        };
        if prev == NIL {
            self.levels[s][price as usize].head = next;
        } else {
            self.nodes[prev as usize].next = next;
        }
        if next == NIL {
            self.levels[s][price as usize].tail = prev;
        } else {
            self.nodes[next as usize].prev = prev;
        }
        let lvl = &mut self.levels[s][price as usize];
        lvl.qty -= qty;
        if lvl.head == NIL {
            self.occ[s][(price / 64) as usize] &= !(1u64 << (price % 64));
        }
    }

    fn top(&self, side: Side) -> Option<(Price, Qty)> {
        let p = self.best(side)?;
        Some((p, self.levels[side as usize][p as usize].qty))
    }

    fn best(&self, side: Side) -> Option<Price> {
        match side {
            Side::Bid => self.scan_down(0, self.max_price.checked_sub(1)?),
            Side::Ask => self.scan_up(1, 0),
        }
    }

    fn next_level(&self, side: Side, from: Price) -> Option<Price> {
        match side {
            Side::Bid => self.scan_down(0, from.checked_sub(1)?),
            Side::Ask => self.scan_up(1, from.checked_add(1)?),
        }
    }

    // ponytail: single-level bitmap, so a best-price lookup walks max_price/64
    // words worst case (1024 for a 65k-tick book, all in L1). Add a summary
    // word over the bitmap if the tick range goes past ~1M.
    fn scan_down(&self, s: usize, from: Price) -> Option<Price> {
        if from >= self.max_price {
            return None;
        }
        let mut w = (from / 64) as usize;
        let mut word = self.occ[s][w] & (u64::MAX >> (63 - from % 64));
        loop {
            if word != 0 {
                return Some(w as u32 * 64 + 63 - word.leading_zeros());
            }
            w = w.checked_sub(1)?;
            word = self.occ[s][w];
        }
    }

    fn scan_up(&self, s: usize, from: Price) -> Option<Price> {
        let mut w = (from / 64) as usize;
        let mut word = *self.occ[s].get(w)? & (u64::MAX << (from % 64));
        loop {
            if word != 0 {
                return Some(w as u32 * 64 + word.trailing_zeros());
            }
            w += 1;
            word = *self.occ[s].get(w)?;
        }
    }

    // --- arena --------------------------------------------------------------

    fn alloc(&mut self) -> Option<u32> {
        let slot = self.free;
        if slot == NIL {
            return None;
        }
        let n = &mut self.nodes[slot as usize];
        self.free = n.next;
        n.live = true;
        n.prev = NIL;
        n.next = NIL;
        self.resting += 1;
        Some(slot)
    }

    fn free_slot(&mut self, slot: u32) {
        let free = self.free;
        let n = &mut self.nodes[slot as usize];
        n.live = false;
        n.epoch = n.epoch.wrapping_add(1);
        n.qty = 0;
        n.next = free;
        self.free = slot;
        self.resting -= 1;
    }
}

/// Price ladder, asks on top, best prices at the spread.
impl fmt::Display for OrderBook {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "{:>10} | {:^7} | {:<10}", "BID", "PRICE", "ASK")?;
        writeln!(f, "{:->10}-+-{:-^7}-+-{:-<10}", "", "", "")?;
        for &(p, q) in self.levels(Side::Ask, 10).iter().rev() {
            writeln!(f, "{:>10} | {:^7} | {:<10}", "", p, q)?;
        }
        for (p, q) in self.levels(Side::Bid, 10) {
            writeln!(f, "{:>10} | {:^7} | {:<10}", q, p, "")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn book() -> (OrderBook, Vec<Fill>) {
        (OrderBook::new(1000, 8), Vec::new())
    }

    #[test]
    fn rests_when_not_crossing() {
        let (mut b, mut f) = book();
        b.submit(Side::Bid, 100, 5, &mut f).unwrap();
        b.submit(Side::Ask, 101, 7, &mut f).unwrap();
        assert!(f.is_empty());
        assert_eq!(b.best_bid(), Some((100, 5)));
        assert_eq!(b.best_ask(), Some((101, 7)));
        assert_eq!(b.len(), 2);
    }

    #[test]
    fn partial_and_full_fills_are_fifo() {
        let (mut b, mut f) = book();
        let a = b.submit(Side::Bid, 100, 5, &mut f).unwrap();
        let c = b.submit(Side::Bid, 100, 5, &mut f).unwrap();
        b.submit(Side::Ask, 100, 7, &mut f).unwrap();

        assert_eq!(f.len(), 2);
        assert_eq!((f[0].maker, f[0].qty), (a, 5)); // oldest first
        assert_eq!((f[1].maker, f[1].qty), (c, 2));
        assert_eq!(b.best_bid(), Some((100, 3)));
        assert_eq!(b.best_ask(), None); // taker fully filled, nothing rests
        assert_eq!(b.len(), 1);
    }

    #[test]
    fn sweeps_levels_and_rests_remainder() {
        let (mut b, mut f) = book();
        b.submit(Side::Ask, 100, 2, &mut f).unwrap();
        b.submit(Side::Ask, 101, 2, &mut f).unwrap();
        b.submit(Side::Ask, 103, 2, &mut f).unwrap();
        f.clear();

        b.submit(Side::Bid, 102, 10, &mut f).unwrap();
        assert_eq!(
            f.iter().map(|x| (x.price, x.qty)).collect::<Vec<_>>(),
            vec![(100, 2), (101, 2)] // 103 is past the limit
        );
        assert_eq!(b.best_bid(), Some((102, 6)));
        assert_eq!(b.best_ask(), Some((103, 2)));
    }

    #[test]
    fn cancel_by_id() {
        let (mut b, mut f) = book();
        let id = b.submit(Side::Bid, 100, 5, &mut f).unwrap();
        assert_eq!(b.cancel(id), Ok(5));
        assert_eq!(b.best_bid(), None);
        assert!(b.is_empty());
        assert_eq!(b.cancel(id), Err(Reject::UnknownOrder)); // stale handle
    }

    #[test]
    fn filled_handle_is_stale_even_after_slot_reuse() {
        let (mut b, mut f) = book();
        let id = b.submit(Side::Bid, 100, 5, &mut f).unwrap();
        b.submit(Side::Ask, 100, 5, &mut f).unwrap();
        assert!(b.is_empty());
        b.submit(Side::Bid, 99, 1, &mut f).unwrap(); // reuses the slot
        assert_eq!(b.cancel(id), Err(Reject::UnknownOrder));
        assert_eq!(b.best_bid(), Some((99, 1)));
    }

    #[test]
    fn rejects_bad_orders() {
        let (mut b, mut f) = book();
        assert_eq!(b.submit(Side::Bid, 100, 0, &mut f), Err(Reject::ZeroQty));
        assert_eq!(
            b.submit(Side::Bid, 1000, 1, &mut f),
            Err(Reject::PriceOutOfRange)
        );
        for i in 0..8 {
            b.submit(Side::Bid, 100 + i, 1, &mut f).unwrap();
        }
        assert_eq!(b.submit(Side::Bid, 50, 1, &mut f), Err(Reject::BookFull));
        assert!(f.is_empty());
    }

    #[test]
    fn level_qty_stays_consistent_under_churn() {
        let mut b = OrderBook::new(64, 64); // spans a bitmap word boundary
        let mut f = Vec::new();
        let ids: Vec<_> = (0..32)
            .map(|i| b.submit(Side::Bid, 10 + i % 4, 3, &mut f).unwrap())
            .collect();
        for (i, id) in ids.iter().enumerate() {
            if i % 2 == 0 {
                b.cancel(*id).unwrap();
            }
        }
        let total: Qty = b.levels(Side::Bid, 64).iter().map(|l| l.1).sum();
        assert_eq!(total, 16 * 3);
        assert_eq!(b.len(), 16);

        b.submit(Side::Ask, 0, 1000, &mut f).unwrap(); // sweep everything
        assert_eq!(b.best_bid(), None);
        assert_eq!(b.best_ask(), Some((0, 1000 - 16 * 3)));
        assert_eq!(b.levels(Side::Bid, 64), vec![]);
    }
}
