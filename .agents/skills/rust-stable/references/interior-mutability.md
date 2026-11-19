# Internal Mutability

> Modified for this project bundle from [full-stack-skills/rust-skills](https://github.com/full-stack-skills/rust-skills/tree/b8a6af74af28ee86b8cbbbc3075cde0b31a5155e) (Apache-2.0): Corrected misleading interior-mutability advice and nonexistent crate link. Distinguished runtime RefCell failures from compile-time borrow checking.

| Type | Thread Safety Checkpoint | Use Case |
|---|---|---|
| `Cell<T>` | Single-threaded | No runtime borrowing; Copy value or replace entire content. |
| `RefCell<T>` | Single-threaded | Runtime borrowing; Dynamic borrowing, test harnesses. |
| `OnceCell<T>` | Single-threaded | Single initialization; Lazy or deferred initialization. |
| `OnceLock<T>` | Multi-threaded | Single initialization; Global or shared state. |
| `Mutex<T>` | Multi-threaded | Runtime locking for exclusive modification. |
| `RwLock<T>` | Multi-threaded | Runtime locking when read-heavy and measured. |

Rules:

- Interior mutability allows mutation through a shared reference while preserving the type's invariants. Encapsulate it behind an appropriate API rather than treating it as a general borrowing workaround.
- Release synchronous lock guards before awaiting. For async workloads, use the `rust-concurrency` skill if installed or official executor documentation; this is a skill name, not a crate.
- Avoid executing user callbacks, blocking I/O operations, or long-running computations inside locked regions.
- `RefCell` checks borrows at runtime; conflicting `borrow` calls can panic. Keep guards short or handle `try_borrow` errors where the conflict is expected.

Official Sources:

- https://doc.rust-lang.org/std/cell/
  https://doc.rust-lang.org/std/sync/
