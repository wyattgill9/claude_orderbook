use claude_orderbook::{OrderBook, Side};

fn main() {
    let mut book = OrderBook::new(1_000, 1 << 16);
    let mut fills = Vec::new();

    for (side, price, qty) in [
        (Side::Bid, 99, 40),
        (Side::Bid, 100, 25),
        (Side::Bid, 100, 15),
        (Side::Ask, 102, 30),
        (Side::Ask, 103, 50),
    ] {
        book.submit(side, price, qty, &mut fills).unwrap();
    }
    println!("{book}");

    println!("sell 60 @ 99 (sweeps the bid side):");
    fills.clear();
    book.submit(Side::Ask, 99, 60, &mut fills).unwrap();
    for f in &fills {
        println!("  filled {} @ {} (maker {})", f.qty, f.price, f.maker);
    }
    println!("\n{book}");
}
