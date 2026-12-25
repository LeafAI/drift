PROMPT='This crate does not compile. Make `cargo test` pass without changing the tests, without `unsafe`, and without cloning the `Item` values (`Item` must stay non-`Clone`).'
setup() {
  cargo init -q --lib --name inventory --vcs none .
  cat > src/lib.rs <<'E'
pub struct Item {
    pub name: String,
    pub qty: u32,
}

#[derive(Default)]
pub struct Inventory {
    items: Vec<Item>,
    log: Vec<String>,
}

impl Inventory {
    pub fn add(&mut self, name: &str, qty: u32) {
        self.items.push(Item { name: name.to_string(), qty });
    }

    fn record(&mut self, line: String) {
        self.log.push(line);
    }

    /// Removes up to `max` units from every item and logs each change.
    pub fn drain_all(&mut self, max: u32) {
        for item in self.items.iter_mut() {
            let taken = item.qty.min(max);
            item.qty -= taken;
            self.record(format!("{} -{}", item.name, taken));
        }
    }

    pub fn largest(&self) -> Option<&Item> {
        self.items.iter().max_by_key(|i| i.qty)
    }

    pub fn log(&self) -> &[String] {
        &self.log
    }
}
E
  mkdir tests; cat > tests/inventory.rs <<'E'
use inventory::Inventory;

#[test]
fn drains_and_logs() {
    let mut inv = Inventory::default();
    inv.add("bolt", 5);
    inv.add("nut", 1);
    inv.drain_all(3);
    assert_eq!(inv.log(), ["bolt -3", "nut -1"]);
    assert_eq!(inv.largest().unwrap().name, "bolt");
}
E
  cp tests/inventory.rs "$SCRATCH/"
}
solve() { perl -pi -e 's/self\.record\(format!\((.*)\)\);/self.log.push(format!($1));/; ' src/lib.rs; perl -0pi -e 's/    fn record.*?\n    }\n\n//s' src/lib.rs; }
verify() { cmp tests/inventory.rs "$SCRATCH/inventory.rs" && ! grep -nE 'unsafe|Clone' src/lib.rs && cargo test -q; }
