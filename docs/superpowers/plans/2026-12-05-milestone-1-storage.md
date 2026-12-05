# Milestone 1: Storage Foundation — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A tested `rustql-storage` crate: page file on disk, buffer pool, and a persistent byte-keyed B+tree with insert/get/delete/range scan.

**Architecture:** One data file per database, split into 16 KiB pages (page 0 = file header). `DiskManager` reads/writes/allocates pages; `BufferPool` caches them in a fixed set of frames with clock eviction and RAII pin guards; `BTree` stores sorted `(key, value)` byte pairs in slotted-page nodes and is identified by a stable meta page that points at the (changing) root.

**Tech Stack:** Rust 1.100 (edition 2024), `thiserror`; dev: `proptest`, `tempfile`, `criterion`.

**Spec:** `docs/superpowers/specs/2026-12-05-rustql-design.md` (Milestone 1)

## Global Constraints

- Cargo workspace at repo root; this milestone adds only `crates/storage` (package name `rustql-storage`, lib name `rustql_storage`).
- `PAGE_SIZE = 16384` bytes (16 KiB, as InnoDB).
- No storage/parsing crates (no sled, RocksDB, sqlparser). Runtime dependency: `thiserror` only.
- All public fallible functions return `rustql_storage::Result<T>` = `std::result::Result<T, Error>`. No `unwrap()`/`panic!` on paths reachable from bad input or bad files.
- Shell setup before any cargo command: `export PATH="$HOME/.cargo/bin:$PATH"` (bash) — Rust is not on PATH by default here.
- Every task ends with `cargo test -p rustql-storage` and `cargo clippy --workspace --all-targets -- -D warnings` passing.
- Commit messages end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.

## Review Focus

1. **Oversized key/value** (key > 1024 bytes or key+value > 4000 bytes) → `Error::EntryTooLarge`, tree unchanged — never a panic or corrupt page. (Task 4 test `rejects_oversized_entries`)
2. **Reopen without explicit flush** — dropping the `BufferPool` must flush dirty pages so data survives. (Task 2 test `drop_flushes_dirty_pages`, Task 6 test `persists_across_reopen_without_flush`)
3. **Delete everything, then reinsert** — tree still correct and freed pages are reused (file does not keep growing). (Task 5 test `delete_all_then_reinsert_reuses_pages`)
4. **Degenerate ranges** (start > end, `Excluded(k)..Excluded(k)`, empty tree) → empty iterator, no panic. (Task 5 test `degenerate_ranges_are_empty`)
5. **Truncated or foreign file** (length not a multiple of `PAGE_SIZE`, wrong magic) → `Error::Corrupt` on open. (Task 1 tests `open_rejects_bad_magic`, `open_rejects_truncated_file`)

---

## File Structure

```
Cargo.toml                       workspace root
crates/storage/Cargo.toml
crates/storage/src/lib.rs        re-exports: Error, Result, PageId, PAGE_SIZE, DiskManager, BufferPool, BTree
crates/storage/src/error.rs      Error enum + Result alias
crates/storage/src/page.rs       PageId, PAGE_SIZE, PageBuf type
crates/storage/src/disk.rs       DiskManager: file header, page I/O, free list
crates/storage/src/buffer.rs     BufferPool, PageReadGuard, PageWriteGuard, clock eviction
crates/storage/src/btree/mod.rs  BTree: create/open/get/insert/delete/range, RangeIter
crates/storage/src/btree/node.rs slotted-page node view (Leaf / Internal)
crates/storage/tests/btree_props.rs   proptest vs BTreeMap, persistence tests
crates/storage/benches/btree.rs       criterion insert/get benchmarks
.gitignore                       /target
```

---

### Task 1: Workspace scaffold + errors + DiskManager

**Files:**
- Create: `Cargo.toml`, `.gitignore`, `crates/storage/Cargo.toml`, `crates/storage/src/{lib.rs,error.rs,page.rs,disk.rs}`
- Test: unit tests in `crates/storage/src/disk.rs` (`#[cfg(test)] mod tests`)

**Interfaces:**
- Produces:
  - `pub const PAGE_SIZE: usize = 16384;`
  - `#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)] pub struct PageId(pub u64);` with `pub const HEADER: PageId = PageId(0);` (0 also means "none" in on-disk pointers)
  - `pub type PageBuf = [u8; PAGE_SIZE];`
  - `pub enum Error { Io(#[from] std::io::Error), Corrupt(String), PageOutOfBounds(PageId), PoolExhausted, PagePinned(PageId), EntryTooLarge { size: usize, max: usize } }` (thiserror)
  - `DiskManager::open(path: &Path) -> Result<DiskManager>` — creates file with header if missing/empty
  - `DiskManager::read_page(&mut self, id: PageId, buf: &mut PageBuf) -> Result<()>`
  - `DiskManager::write_page(&mut self, id: PageId, buf: &PageBuf) -> Result<()>`
  - `DiskManager::allocate_page(&mut self) -> Result<PageId>` — pops free list, else appends; returned page content is zeroed
  - `DiskManager::deallocate_page(&mut self, id: PageId) -> Result<()>` — pushes onto free list
  - `DiskManager::page_count(&self) -> u64` (includes header page)
  - `DiskManager::sync(&mut self) -> Result<()>` — writes header + `File::sync_all`

Header page layout (little-endian): bytes 0..8 magic `b"RUSTQL\0\x01"`, 8..12 format version `u32 = 1`, 12..20 `page_count: u64`, 20..28 `free_list_head: u64` (0 = empty). A free page stores the next free page id as `u64` LE in bytes 0..8. Header is rewritten on every allocate/deallocate.

- [ ] **Step 1:** Create workspace `Cargo.toml` (`[workspace] members = ["crates/storage"]`, `resolver = "3"`), `.gitignore` with `/target`, crate `Cargo.toml` (edition 2024, deps `thiserror = "2"`, dev-deps `tempfile = "3"`), and `error.rs`/`page.rs`/`lib.rs` with the types above. Run `cargo build -p rustql-storage` → compiles.
- [ ] **Step 2: Write failing tests** in `disk.rs`:
  - `new_file_has_only_header`: open fresh temp path → `page_count() == 1`.
  - `write_read_roundtrip`: allocate → `PageId(1)`; write buffer filled with `0xAB`; read back equals.
  - `reopen_preserves_pages`: allocate 3, write distinct bytes, `sync`, drop, reopen → `page_count() == 4`, contents equal.
  - `deallocate_then_allocate_reuses`: allocate 1,2,3; deallocate 2; next allocate == `PageId(2)` and is zeroed.
  - `read_out_of_bounds`: `read_page(PageId(99))` → `Err(Error::PageOutOfBounds(PageId(99)))`.
  - `open_rejects_bad_magic`: file of `PAGE_SIZE` zero bytes → `Err(Error::Corrupt(_))`.
  - `open_rejects_truncated_file`: valid file truncated to `PAGE_SIZE + 100` bytes → `Err(Error::Corrupt(_))`.
- [ ] **Step 3:** Run `cargo test -p rustql-storage disk` → FAIL (unimplemented).
- [ ] **Step 4:** Implement `DiskManager` (holds `File`, cached header fields). Reading/writing page 0 via `read_page`/`write_page` is an error (`PageOutOfBounds(HEADER)`) — header is private.
- [ ] **Step 5:** Run tests + clippy → PASS.
- [ ] **Step 6:** Commit `feat(storage): workspace scaffold and disk manager`.

---

### Task 2: BufferPool

**Files:**
- Create: `crates/storage/src/buffer.rs`
- Test: unit tests in `buffer.rs`

**Interfaces:**
- Consumes: `DiskManager` API (Task 1).
- Produces (all methods take `&self`; pool is `Send + Sync`, shared as `Arc<BufferPool>`):
  - `BufferPool::new(disk: DiskManager, capacity: usize) -> BufferPool`
  - `fetch_read(&self, id: PageId) -> Result<PageReadGuard<'_>>`
  - `fetch_write(&self, id: PageId) -> Result<PageWriteGuard<'_>>` — marks frame dirty
  - `new_page(&self) -> Result<PageWriteGuard<'_>>` — allocates on disk, zeroed frame, dirty
  - `delete_page(&self, id: PageId) -> Result<()>` — `Err(PagePinned(id))` if pinned; drops frame (no write-back) and deallocates
  - `flush_all(&self) -> Result<()>` — writes dirty frames, then `disk.sync()`
  - `PageReadGuard: Deref<Target = PageBuf>` + `fn page_id(&self) -> PageId`; `PageWriteGuard: DerefMut<Target = PageBuf>` + `page_id()`. Dropping a guard unpins.
  - `impl Drop for BufferPool` → best-effort `flush_all()` (ignore error).

Design: `inner: Mutex<Inner>` (page table `HashMap<PageId, usize>`, per-frame `pin_count`, `dirty`, `ref_bit`, clock hand, `DiskManager`) plus `frames: Vec<RwLock<Box<PageBuf>>>`. Clock eviction: skip pinned frames, clear ref bits, evict first unpinned frame with ref bit 0; write it back if dirty. If every frame is pinned → `Err(PoolExhausted)`. Never hold the `inner` mutex while blocking on a frame lock held by another guard (pin under the mutex, release it, then lock the frame).

- [ ] **Step 1: Write failing tests:**
  - `new_page_write_then_read`: capacity 4; `new_page`, write `[7; PAGE_SIZE]`, drop guard; `fetch_read` equals.
  - `eviction_round_trips_through_disk`: capacity 2; create 10 pages each filled with its index byte (drop guards); fetch each → correct contents.
  - `all_pinned_is_exhausted`: capacity 2; hold two guards; `new_page()` → `Err(PoolExhausted)`.
  - `delete_pinned_page_fails`: holding guard for id → `delete_page(id)` → `Err(PagePinned(id))`; after drop → `Ok`.
  - `drop_flushes_dirty_pages`: write page, drop pool (no `flush_all`), reopen DiskManager → bytes present.
  - `concurrent_readers`: `Arc<BufferPool>`, 4 threads × 1000 `fetch_read` on 8 pages with capacity 4 → all reads correct, no deadlock.
- [ ] **Step 2:** Run `cargo test -p rustql-storage buffer` → FAIL.
- [ ] **Step 3:** Implement per the design above.
- [ ] **Step 4:** Run tests + clippy → PASS.
- [ ] **Step 5:** Commit `feat(storage): buffer pool with clock eviction`.

---

### Task 3: Slotted node page

**Files:**
- Create: `crates/storage/src/btree/node.rs`, `crates/storage/src/btree/mod.rs` (module decl only for now)
- Test: unit tests in `node.rs`

**Interfaces:**
- Produces (`pub(crate)`; operate on `&PageBuf` / `&mut PageBuf`, no I/O):
  - `enum NodeKind { Leaf, Internal }`
  - `fn init(buf: &mut PageBuf, kind: NodeKind)`; `fn kind(buf: &PageBuf) -> Result<NodeKind>` (`Corrupt` on unknown type byte)
  - `fn len(buf) -> usize`; `fn key_at(buf, i) -> &[u8]`; `fn value_at(buf, i) -> &[u8]` (leaf); `fn child_at(buf, i) -> PageId` (internal)
  - `fn search(buf, key: &[u8]) -> Result<usize, usize>` (binary search over slots, like `slice::binary_search`)
  - `fn leaf_insert_at(buf, i, key, value) -> bool` / `fn internal_insert_at(buf, i, key, child) -> bool` — `false` if no room even after compaction
  - `fn remove_at(buf, i)`; `fn set_value_at`-style upsert is done as remove + insert
  - `fn aux(buf) -> PageId` / `fn set_aux(buf, PageId)` — leaf: next-leaf pointer; internal: leftmost child
  - `fn used_bytes(buf) -> usize` (header + slots + live cells), `fn free_bytes(buf) -> usize`
  - `pub const MAX_KEY: usize = 1024; pub const MAX_ENTRY: usize = 4000;`

Layout: header 16 bytes = type `u8` (1 leaf, 2 internal), pad `u8`, `cell_count: u16`, `free_start: u16` (end of slot array), `free_end: u16` (start of cell area), `aux: u64`. Slot array of `u16` cell offsets sorted by key, growing up from byte 16; cells grow down from the page end. Leaf cell: `key_len u16, val_len u16, key, value`. Internal cell: `key_len u16, child u64, key`. Internal semantics: keys `< key[0]` go to `aux`; keys `>= key[i]` (and `< key[i+1]`) go to `child_at(i)`. Compaction rewrites cells contiguously when contiguous free space is short but total free space suffices.

- [ ] **Step 1: Write failing tests:**
  - `leaf_insert_keeps_sorted_order`: insert keys `b"c", b"a", b"b"` at `search` positions → `key_at(0..3) == [a,b,c]`, values match.
  - `internal_children_route`: aux = 10, insert `(b"m", 20)` → `child_at(0) == PageId(20)`, `aux == PageId(10)`.
  - `fills_until_false`: insert 100-byte entries until `false`; then `free_bytes() < 100 + overhead`, no panic.
  - `remove_then_compaction_reuses_space`: fill page, remove every other entry, insert entries totalling the freed space minus slack → all succeed.
  - `unknown_type_is_corrupt`: zeroed page → `kind()` is `Err(Corrupt)`.
- [ ] **Step 2:** Run `cargo test -p rustql-storage node` → FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run tests + clippy → PASS.
- [ ] **Step 5:** Commit `feat(storage): slotted-page B+tree node layout`.

---

### Task 4: BTree create/open/get/insert with splits

**Files:**
- Modify: `crates/storage/src/btree/mod.rs`, `crates/storage/src/lib.rs` (export `BTree`)
- Test: unit tests in `btree/mod.rs`

**Interfaces:**
- Consumes: `BufferPool` (Task 2), `node` (Task 3).
- Produces:
  - `pub struct BTree { pool: Arc<BufferPool>, meta: PageId }`
  - `BTree::create(pool: Arc<BufferPool>) -> Result<BTree>` — allocates meta page (bytes 0..8 = root `PageId` LE) and an empty leaf root
  - `BTree::open(pool: Arc<BufferPool>, meta: PageId) -> BTree`; `fn meta_page(&self) -> PageId`
  - `fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>>`
  - `fn insert(&mut self, key: &[u8], value: &[u8]) -> Result<Option<Vec<u8>>>` — upsert; returns previous value
  - Concurrency: single writer (`&mut self`); concurrent latching is deferred to Milestone 5.

Insert: validate sizes first (`EntryTooLarge { size, max }` with `max = MAX_KEY` for keys or `MAX_ENTRY` for key+value). Recursive descent returning `Option<(separator_key: Vec<u8>, new_right: PageId)>`. Leaf split: move the upper half of entries **by bytes** to a new leaf, link `new.aux = old.aux; old.aux = new`, separator = first key of the new leaf. Internal split: middle key moves up; its child becomes the new node's `aux`. Root split: new internal root with `aux = old_root`, one cell `(sep, new_right)`; update meta page.

- [ ] **Step 1: Write failing tests** (temp file, pool capacity 16 unless noted):
  - `empty_tree_get_none`.
  - `insert_then_get`; `upsert_returns_old_value` (`insert(k, v2)` returns `Some(v1)`, `get` → `v2`); `empty_key_and_value_allowed`.
  - `many_sequential_inserts_split_and_evict`: 20_000 keys `format!("key{i:08}")` with 100-byte values → every key `get`s back correctly; tree height > 1 (meta root is an internal node).
  - `random_order_inserts`: 5_000 keys in shuffled order (fixed seed, simple LCG — no `rand` dep) → all retrievable.
  - `rejects_oversized_entries`: key of 1025 bytes → `EntryTooLarge { size: 1025, max: 1024 }`; key 10 + value 3991 → `EntryTooLarge { size: 4001, max: 4000 }`; afterwards `get` of a previously inserted key still works.
- [ ] **Step 2:** Run `cargo test -p rustql-storage btree` → FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run tests + clippy → PASS.
- [ ] **Step 5:** Commit `feat(storage): B+tree insert and lookup with node splits`.

---

### Task 5: BTree delete with merges + range scan

**Files:**
- Modify: `crates/storage/src/btree/mod.rs`
- Test: unit tests in `btree/mod.rs`

**Interfaces:**
- Produces:
  - `fn delete(&mut self, key: &[u8]) -> Result<Option<Vec<u8>>>`
  - `fn range(&self, start: Bound<&[u8]>, end: Bound<&[u8]>) -> Result<RangeIter>` and `fn iter(&self) -> Result<RangeIter>` (= full range)
  - `pub struct RangeIter` implementing `Iterator<Item = Result<(Vec<u8>, Vec<u8>)>>`; it buffers one leaf's matching entries at a time (copied out; holds no page guards between `next` calls) and follows `aux` next-leaf links.

Delete: recursive; after removing from a child, if the child's `used_bytes < PAGE_SIZE / 4`, merge it with an adjacent sibling (prefer right) **only if** both fit in one page (for internal nodes include the pulled-down separator); remove the separator from the parent and `pool.delete_page` the emptied node. No redistribution (my call; keeps M1 simple). If the root is internal with zero keys, its `aux` child becomes the root and the old root page is freed.

- [ ] **Step 1: Write failing tests:**
  - `delete_returns_old_value_and_removes`; `delete_missing_is_none`.
  - `range_bounds`: keys `k00..k99`; `range(Included(k10), Excluded(k20))` → exactly `k10..k19` in order; `Unbounded..Included(k05)` → 6 keys; `Excluded(k97)..Unbounded` → `k98, k99`.
  - `iter_spans_many_leaves`: 20_000 keys → `iter()` yields all, strictly ascending.
  - `degenerate_ranges_are_empty`: start > end, `Excluded(k)..Excluded(k)`, and empty tree → zero items, no error.
  - `delete_all_then_reinsert_reuses_pages`: insert 20_000, delete all, note `page_count`, reinsert 20_000, `flush_all` → `page_count` grows by at most 10% over the first peak; all keys readable. (Expose `BufferPool::page_count(&self) -> u64` delegating to the disk manager for this test.)
- [ ] **Step 2:** Run `cargo test -p rustql-storage btree` → FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run tests + clippy → PASS.
- [ ] **Step 5:** Commit `feat(storage): B+tree delete with merges and range scans`.

---

### Task 6: Property tests, persistence, benchmarks, README

**Files:**
- Create: `crates/storage/tests/btree_props.rs`, `crates/storage/benches/btree.rs`, `README.md`
- Modify: `crates/storage/Cargo.toml` (dev-deps `proptest = "1"`, `criterion = "0.5"`; `[[bench]] name = "btree" harness = false`)

**Interfaces:**
- Consumes: public `BTree`, `BufferPool`, `DiskManager` API only (integration tests).

- [ ] **Step 1: Write tests:**
  - `matches_btreemap` (proptest, 64 cases): sequence of up to 2_000 ops `Insert(key: Vec<u8> len 0..64, val: Vec<u8> len 0..512) | Delete(key) | Get(key)` over a small key alphabet (so deletes hit); pool capacity 8. After each op the return value equals `BTreeMap`'s; at the end `iter()` equals the map's entries.
  - `range_matches_btreemap` (proptest): random contents + random bounds → `range` output equals `BTreeMap::range` (skip cases where std would panic: start > end, or equal excluded bounds — assert ours is empty there instead).
  - `persists_across_reopen_without_flush`: insert 5_000, drop tree and pool (no flush), reopen `DiskManager` → `BufferPool` → `BTree::open(meta)` → all keys present.
- [ ] **Step 2:** Run `cargo test -p rustql-storage --test btree_props` → PASS (fix any bugs found via systematic debugging; add a regression unit test for each).
- [ ] **Step 3:** Add criterion benches `insert_sequential_100k`, `insert_random_100k`, `get_random_100k` (pool capacity 1024). Run `cargo bench -p rustql-storage --no-run` → builds.
- [ ] **Step 4:** Write `README.md`: what RustQL is (learning-focused, InnoDB-style DBMS in Rust), milestone roadmap from the spec with M1 marked done, how to build/test/bench, storage architecture in a short diagram (DiskManager → BufferPool → BTree).
- [ ] **Step 5:** Run full verification: `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all -- --check` → all clean.
- [ ] **Step 6:** Commit `test(storage): property tests, persistence test, benchmarks; add README`.
