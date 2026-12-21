//! Multi-`Slot` unified-RAM scheduler.
//!
//! [`SlotScheduler`] owns one [`SlotSupervisor`] per loaded `Slot`,
//! accounts each `Slot`'s estimated unified-RAM bytes against
//! [`MemoryBudget::allocatable_bytes`], and evicts least-recently-used
//! (LRU) unpinned `Slots` when a new `Slot` would not otherwise fit.
//!
//! Accounting in M6 is estimated only: the sum of
//! `Slot::estimated_ram_bytes` (derived from `Recipe` memory
//! estimates) over live `Slots`. Live sysfs `GTT`/`VRAM` telemetry
//! integration is M7/M9 work; the scheduler does not read sysfs.
//!
//! Concurrency shape: every mutating method takes `&mut self` and
//! there is no interior mutability and no lock held across `.await`.
//! Callers that need shared access (the M7 gateway) wrap the
//! scheduler in `Arc<tokio::sync::Mutex<SlotScheduler>>` and hold
//! that `tokio` lock across `ensure_loaded`/`unload` awaits to
//! serialize loads and evictions, rather than using a `std` lock.
//!
//! The scheduler's copy of each `Slot` is authoritative for LRU
//! ordering (`last_used_at_unix_ms`, `pinned`): supervisor state
//! transitions stamp wall-clock time into the supervisor's own copy,
//! so after a successful start the scheduler overwrites
//! `last_used_at_unix_ms` with the caller-supplied `now_ms`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use strixd_core::{Engine, ExecutionMode, MemoryBudget, Recipe, Slot, SlotState};

use crate::adapters::{EngineAdapter, LaunchRequest};
use crate::error::RuntimeError;
use crate::supervisor::{SlotLaunch, SlotSupervisor};

/// Factory producing a fresh boxed `EngineAdapter` for an `Engine`.
///
/// Each `SlotSupervisor` owns its adapter, so every load needs a new
/// boxed adapter. Adapters are `'static` structs, so
/// `Box<dyn EngineAdapter>` is sufficient. Production callers pass
/// `Arc::new(|engine| crate::adapter_for(engine))`; tests pass a
/// factory returning a fake adapter.
pub type AdapterFactory = Arc<dyn Fn(Engine) -> Box<dyn EngineAdapter> + Send + Sync>;

/// One loaded `Slot` plus the supervisor running its child process.
struct ManagedSlot {
    slot: Slot,
    supervisor: SlotSupervisor,
    /// In-flight requests currently served by this Slot. Slots with
    /// users > 0 are never eviction victims (an active response must
    /// not lose its Engine mid-stream).
    users: u32,
}

/// Enforces a [`MemoryBudget`] across concurrent `Slots` with LRU
/// eviction of idle unpinned `Slots` and pin protection.
pub struct SlotScheduler {
    budget: MemoryBudget,
    factory: AdapterFactory,
    slots: Vec<ManagedSlot>,
}

impl SlotScheduler {
    /// Creates an empty scheduler accounting against `budget`, using
    /// `factory` to build one adapter (and supervisor) per new `Slot`.
    #[must_use]
    pub fn new(budget: MemoryBudget, factory: AdapterFactory) -> Self {
        Self {
            budget,
            factory,
            slots: Vec::new(),
        }
    }

    /// Estimated unified-RAM bytes a `Recipe` with `ram_gib` needs.
    ///
    /// Equivalent to the free [`estimated_bytes`] helper.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::InvalidLaunch`] when `ram_gib` is not
    /// positive and finite, rounds to zero bytes, or overflows `u64`.
    pub fn estimated_bytes(ram_gib: f64) -> Result<u64, RuntimeError> {
        crate::scheduler::estimated_bytes(ram_gib)
    }

    /// Unified-RAM bytes available for active `Slots` after reserve:
    /// `MemoryBudget::allocatable_bytes()`.
    #[must_use]
    pub const fn allocatable(&self) -> u64 {
        self.budget.allocatable_bytes()
    }

    /// Estimated bytes accounted to live `Slots`.
    ///
    /// Dead `Slots` (child exited while `Running`/`Starting`) are
    /// pruned first, so this takes `&mut self`.
    pub fn used_bytes(&mut self) -> u64 {
        self.prune_dead();
        self.used_bytes_unpruned()
    }

    /// Returns the live `Slot` for `slot_id`, loading it if needed.
    ///
    /// If `slot_id` is already loaded, its `last_used_at_unix_ms` is
    /// updated to `now_ms` and it is returned unchanged (no second
    /// spawn). Otherwise the needed bytes are derived from
    /// `recipe.memory.estimated_ram_gib`; when they do not fit,
    /// least-recently-used unpinned `Slots` are evicted (oldest
    /// `last_used_at_unix_ms` first, ties broken by slot id) until
    /// the new `Slot` fits. Pinned `Slots` are never evicted: when
    /// pinned bytes plus the new need exceed the allocatable budget,
    /// [`RuntimeError::BudgetExceeded`] is returned and nothing is
    /// evicted. The launch command is built and validated before any
    /// eviction, so an [`RuntimeError::InvalidLaunch`] also evicts
    /// nothing. On health failure the supervisor has already killed
    /// and reaped the child; the failed `Slot` is not retained and
    /// the error is propagated.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::InvalidLaunch`] for a blank `slot_id`,
    /// negative `now_ms`, a non-positive/non-finite/overflowing
    /// `estimated_ram_gib`, or an adapter launch failure;
    /// [`RuntimeError::BudgetExceeded`] when the need can never fit
    /// the allocatable budget; and the supervisor's spawn/health
    /// errors (`Io`, `HealthTimeout`) unchanged.
    #[allow(clippy::too_many_arguments)] // Flat launch parameters mandated by the M6 API.
    pub async fn ensure_loaded(
        &mut self,
        slot_id: &str,
        recipe: &Recipe,
        model_path: PathBuf,
        host: String,
        port: u16,
        mode: ExecutionMode,
        image: Option<String>,
        now_ms: i64,
        health_timeout: Duration,
        health_interval: Duration,
    ) -> Result<&Slot, RuntimeError> {
        if slot_id.is_empty() || slot_id.chars().any(char::is_whitespace) {
            return Err(RuntimeError::InvalidLaunch(format!(
                "invalid slot id: {slot_id:?}"
            )));
        }
        if now_ms < 0 {
            return Err(RuntimeError::InvalidLaunch(format!(
                "slot {slot_id} last_used_at_unix_ms must not be negative: {now_ms}"
            )));
        }

        self.prune_dead();
        let existing = self
            .slots
            .iter()
            .position(|managed| managed.slot.id == slot_id);
        if let Some(index) = existing {
            self.slots[index].slot.last_used_at_unix_ms = now_ms;
            return Ok(&self.slots[index].slot);
        }

        let need = Self::estimated_bytes(recipe.memory.estimated_ram_gib)?;
        let allocatable = self.allocatable();
        let used = self.used_bytes_unpruned();
        if need > allocatable {
            return Err(RuntimeError::BudgetExceeded {
                needed_bytes: need,
                allocatable_bytes: allocatable,
                used_bytes: used,
            });
        }
        if self.protected_used_bytes().saturating_add(need) > allocatable {
            return Err(RuntimeError::BudgetExceeded {
                needed_bytes: need,
                allocatable_bytes: allocatable,
                used_bytes: used,
            });
        }

        // Build and validate the launch before evicting anything, so
        // an invalid request never destroys already-loaded Slots.
        let adapter = (self.factory)(recipe.engine);
        let health_url = adapter.health_url(&host, port);
        let mut request = LaunchRequest::new(recipe.clone(), model_path, host, port);
        request.mode = mode;
        request.container_image = image;
        request.slot_name = sanitize_slot_name(slot_id);
        let command = adapter.build_command(&request)?;

        let provisional = Slot {
            id: slot_id.to_string(),
            recipe_id: recipe.id.clone(),
            engine: recipe.engine,
            state: SlotState::Pending,
            pinned: false,
            estimated_ram_bytes: need,
            pid: None,
            last_used_at_unix_ms: now_ms,
        };
        provisional.validate().map_err(|error| {
            RuntimeError::InvalidLaunch(format!("invalid slot {slot_id}: {error}"))
        })?;

        while self.used_bytes_unpruned().saturating_add(need) > allocatable {
            let Some(index) = self.lru_victim_index() else {
                return Err(RuntimeError::BudgetExceeded {
                    needed_bytes: need,
                    allocatable_bytes: allocatable,
                    used_bytes: self.used_bytes_unpruned(),
                });
            };
            self.slots[index].supervisor.stop().await?;
            self.slots.remove(index);
        }

        let fallback = provisional.clone();
        let mut supervisor = SlotSupervisor::new(adapter);
        let launch = SlotLaunch::new(provisional, command, health_url)
            .with_health(health_timeout, health_interval);
        // On error the supervisor has killed/reaped any child it
        // spawned (health timeout) and is dropped here, unretained.
        supervisor.start(launch).await?;
        let mut slot = supervisor.slot().cloned().unwrap_or(fallback);
        slot.state = SlotState::Running;
        slot.pinned = false;
        slot.last_used_at_unix_ms = now_ms;

        self.slots.push(ManagedSlot {
            slot,
            supervisor,
            users: 0,
        });
        match self.slots.last() {
            Some(managed) => Ok(&managed.slot),
            None => Err(RuntimeError::InvalidLaunch(
                "slot lost immediately after successful start".to_string(),
            )),
        }
    }

    /// Marks `slot_id` pinned (never evicted) or unpinned.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::SlotNotFound`] when no live `Slot`
    /// has that id.
    pub fn pin(&mut self, slot_id: &str, pinned: bool) -> Result<(), RuntimeError> {
        self.prune_dead();
        let Some(managed) = self
            .slots
            .iter_mut()
            .find(|managed| managed.slot.id == slot_id)
        else {
            return Err(RuntimeError::SlotNotFound {
                slot_id: slot_id.to_string(),
            });
        };
        managed.slot.pinned = pinned;
        Ok(())
    }

    /// Updates `last_used_at_unix_ms` for `slot_id` to `now_ms`.
    ///
    /// Returns `false` (changing nothing) for an unknown or dead
    /// `Slot`, or when `now_ms` is negative.
    pub fn touch(&mut self, slot_id: &str, now_ms: i64) -> bool {
        if now_ms < 0 {
            return false;
        }
        self.prune_dead();
        match self
            .slots
            .iter_mut()
            .find(|managed| managed.slot.id == slot_id)
        {
            Some(managed) => {
                managed.slot.last_used_at_unix_ms = now_ms;
                true
            }
            None => false,
        }
    }

    /// Stops and removes `slot_id` if loaded.
    ///
    /// Returns `Ok(false)` when no live `Slot` has that id.
    ///
    /// # Errors
    ///
    /// Propagates the supervisor stop error.
    /// Records the start of an in-flight request on `slot_id`.
    /// In-use Slots are eviction-protected until [`Self::unmark_in_use`].
    /// Returns `false` for unknown/dead slots.
    pub fn mark_in_use(&mut self, slot_id: &str) -> bool {
        self.prune_dead();
        match self
            .slots
            .iter_mut()
            .find(|managed| managed.slot.id == slot_id)
        {
            Some(managed) => {
                managed.users = managed.users.saturating_add(1);
                true
            }
            None => false,
        }
    }

    /// Releases one in-flight request previously recorded with
    /// [`Self::mark_in_use`]. Returns `false` for unknown slots.
    pub fn unmark_in_use(&mut self, slot_id: &str) -> bool {
        match self
            .slots
            .iter_mut()
            .find(|managed| managed.slot.id == slot_id)
        {
            Some(managed) => {
                managed.users = managed.users.saturating_sub(1);
                true
            }
            None => false,
        }
    }

    /// Whether `slot_id` currently serves in-flight requests.
    #[must_use]
    pub fn in_use_count(&mut self, slot_id: &str) -> u32 {
        self.prune_dead();
        self.slots
            .iter()
            .find(|managed| managed.slot.id == slot_id)
            .map_or(0, |managed| managed.users)
    }

    pub async fn unload(&mut self, slot_id: &str) -> Result<bool, RuntimeError> {
        self.prune_dead();
        let Some(index) = self
            .slots
            .iter()
            .position(|managed| managed.slot.id == slot_id)
        else {
            return Ok(false);
        };
        self.slots[index].supervisor.stop().await?;
        self.slots.remove(index);
        Ok(true)
    }

    /// Snapshots of live `Slots`, sorted by
    /// `last_used_at_unix_ms` ascending (LRU first, ties broken by
    /// slot id). Dead `Slots` are pruned first.
    #[must_use]
    pub fn list_slots(&mut self) -> Vec<Slot> {
        self.prune_dead();
        let mut slots: Vec<Slot> = self
            .slots
            .iter()
            .map(|managed| managed.slot.clone())
            .collect();
        slots.sort_by(|left, right| {
            left.last_used_at_unix_ms
                .cmp(&right.last_used_at_unix_ms)
                .then_with(|| left.id.cmp(&right.id))
        });
        slots
    }

    /// Removes `Slots` whose child exited while `Running` or
    /// `Starting`. Polled supervisors reap exited children through
    /// `try_wait`, so a pruned crash leaves no zombie behind.
    pub fn prune_dead(&mut self) {
        let mut index = self.slots.len();
        while index > 0 {
            index -= 1;
            let dead = {
                let managed = &mut self.slots[index];
                matches!(managed.slot.state, SlotState::Running | SlotState::Starting)
                    && !managed.supervisor.is_running()
            };
            if dead {
                self.slots.remove(index);
            }
        }
    }

    fn used_bytes_unpruned(&self) -> u64 {
        self.slots.iter().fold(0_u64, |total, managed| {
            total.saturating_add(managed.slot.estimated_ram_bytes)
        })
    }

    /// Bytes that can never be evicted right now: pinned Slots plus
    /// Slots with in-flight requests.
    fn protected_used_bytes(&self) -> u64 {
        self.slots
            .iter()
            .filter(|managed| managed.slot.pinned || managed.users > 0)
            .fold(0_u64, |total, managed| {
                total.saturating_add(managed.slot.estimated_ram_bytes)
            })
    }

    fn lru_victim_index(&self) -> Option<usize> {
        self.slots
            .iter()
            .enumerate()
            .filter(|(_, managed)| !managed.slot.pinned && managed.users == 0)
            .min_by(|(_, left), (_, right)| {
                left.slot
                    .last_used_at_unix_ms
                    .cmp(&right.slot.last_used_at_unix_ms)
                    .then_with(|| left.slot.id.cmp(&right.slot.id))
            })
            .map(|(index, _)| index)
    }
}

/// Converts an estimated-RAM figure in `GiB` (`1024^3` bytes) to
/// bytes, rounding up so any positive estimate accounts for at
/// least one byte.
///
/// # Errors
///
/// Returns [`RuntimeError::InvalidLaunch`] when `ram_gib` is not
/// positive and finite, rounds to zero bytes, or overflows `u64`.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub fn estimated_bytes(ram_gib: f64) -> Result<u64, RuntimeError> {
    if !ram_gib.is_finite() || ram_gib <= 0.0 {
        return Err(RuntimeError::InvalidLaunch(format!(
            "estimated_ram_gib must be positive and finite: {ram_gib}"
        )));
    }
    let ceil_bytes = (ram_gib * 1_073_741_824.0).ceil();
    // 2^64 as `f64`: any larger finite ceiling overflows `u64`.
    if ceil_bytes >= 18_446_744_073_709_551_616.0 {
        return Err(RuntimeError::InvalidLaunch(format!(
            "estimated_ram_gib overflows u64 bytes: {ram_gib}"
        )));
    }
    // Checked above: finite, `> 0`, ceiling already applied, and
    // `< 2^64`, so the cast cannot truncate or lose a sign.
    let bytes = ceil_bytes as u64;
    if bytes == 0 {
        return Err(RuntimeError::InvalidLaunch(format!(
            "estimated_ram_gib rounds to zero bytes: {ram_gib}"
        )));
    }
    Ok(bytes)
}

fn sanitize_slot_name(slot_id: &str) -> String {
    let mut out: String = slot_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                ch
            } else {
                '-'
            }
        })
        .collect();
    if out.is_empty() {
        out.push_str("strixd-slot");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use strixd_core::{ArtifactTier, RecipeArtifact, RecipeLaunch, RecipeMemory};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    const GIB: u64 = 1024 * 1024 * 1024;

    /// Test double whose launch command is always `sleep 30` by argv,
    /// regardless of `Engine`, host, or port. Health is still polled
    /// at the requested `host:port`, so tests point it at a loopback
    /// health server (or a closed port for the timeout case).
    struct FakeAdapter {
        engine: Engine,
    }

    impl EngineAdapter for FakeAdapter {
        fn engine(&self) -> Engine {
            self.engine
        }

        fn binary_name(&self) -> &'static str {
            "sleep"
        }

        fn health_url(&self, host: &str, port: u16) -> String {
            format!("http://{host}:{port}/health")
        }

        fn build_command(&self, req: &LaunchRequest) -> Result<crate::LaunchCommand, RuntimeError> {
            Ok(crate::LaunchCommand {
                program: "sleep".to_string(),
                args: vec!["30".to_string()],
                env: Vec::new(),
                mode: req.mode,
                container_image: req.container_image.clone(),
                container_name: None,
            })
        }
    }

    fn fake_factory() -> AdapterFactory {
        Arc::new(|engine| Box::new(FakeAdapter { engine }) as Box<dyn EngineAdapter>)
    }

    fn recipe(slot_id: &str, estimated_ram_gib: f64) -> Recipe {
        Recipe {
            schema: "strixd.recipe.v1".to_string(),
            id: format!("test/{slot_id}"),
            name: "Test Model".to_string(),
            engine: Engine::LlamaCpp,
            context_length: 32_768,
            revision: None,
            sha256: None,
            memory: RecipeMemory {
                estimated_ram_gib,
                min_host_ram_gib: 32,
            },
            launch: RecipeLaunch {
                extra_args: Vec::new(),
            },
            artifacts: vec![RecipeArtifact {
                kind: "weights".to_string(),
                tier: ArtifactTier::ModelDir,
                source: "local://model.gguf".to_string(),
                revision: None,
                sha256: None,
            }],
            overlays: Vec::new(),
            drafter: None,
            vision: None,
        }
    }

    fn budget(allocatable_bytes: u64) -> MemoryBudget {
        MemoryBudget {
            max_bytes: allocatable_bytes,
            reserve_bytes: 0,
        }
    }

    async fn spawn_health_server() -> (u16, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind health");
        let port = listener.local_addr().expect("health addr").port();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut request = [0_u8; 1024];
                    let _ = socket.read(&mut request).await;
                    let _ = socket
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                        )
                        .await;
                    let _ = socket.flush().await;
                });
            }
        });
        (port, handle)
    }

    async fn load_result(
        scheduler: &mut SlotScheduler,
        slot_id: &str,
        gib: f64,
        now_ms: i64,
        port: u16,
        health_timeout: Duration,
    ) -> Result<Slot, RuntimeError> {
        let recipe = recipe(slot_id, gib);
        match scheduler
            .ensure_loaded(
                slot_id,
                &recipe,
                PathBuf::from("/models/model.gguf"),
                "127.0.0.1".to_string(),
                port,
                ExecutionMode::Native,
                None,
                now_ms,
                health_timeout,
                Duration::from_millis(25),
            )
            .await
        {
            Ok(slot) => Ok(slot.clone()),
            Err(error) => Err(error),
        }
    }

    async fn load_ok(
        scheduler: &mut SlotScheduler,
        slot_id: &str,
        gib: f64,
        now_ms: i64,
        port: u16,
    ) -> Slot {
        load_result(
            scheduler,
            slot_id,
            gib,
            now_ms,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect("load slot")
    }

    async fn unload_all(scheduler: &mut SlotScheduler) {
        let ids: Vec<String> = scheduler
            .list_slots()
            .iter()
            .map(|slot| slot.id.clone())
            .collect();
        for id in ids {
            scheduler.unload(&id).await.expect("unload all");
        }
    }

    fn slot_ids(scheduler: &mut SlotScheduler) -> Vec<String> {
        scheduler
            .list_slots()
            .iter()
            .map(|slot| slot.id.clone())
            .collect()
    }

    async fn pid_gone(pid: u32) -> bool {
        for _ in 0..50 {
            if std::fs::metadata(format!("/proc/{pid}")).is_err() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    #[tokio::test]
    async fn concurrent_small_slots_coexist_and_used_sums() {
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(100 * GIB), fake_factory());
        load_ok(&mut scheduler, "a", 10.0, 1000, port).await;
        load_ok(&mut scheduler, "b", 10.0, 2000, port).await;
        load_ok(&mut scheduler, "c", 10.0, 3000, port).await;

        assert_eq!(scheduler.used_bytes(), 30 * GIB);
        let slots = scheduler.list_slots();
        assert_eq!(
            slots
                .iter()
                .map(|slot| slot.id.as_str())
                .collect::<Vec<_>>(),
            ["a", "b", "c"]
        );
        assert_eq!(
            slots
                .iter()
                .map(|slot| slot.last_used_at_unix_ms)
                .collect::<Vec<_>>(),
            [1000, 2000, 3000]
        );
        assert!(slots.iter().all(|slot| slot.pid.is_some()));
        assert!(slots.iter().all(|slot| slot.state == SlotState::Running));

        unload_all(&mut scheduler).await;
        assert_eq!(scheduler.used_bytes(), 0);
        assert_eq!(scheduler.list_slots().len(), 0);
        server.abort();
    }

    #[tokio::test]
    async fn lru_eviction_evicts_oldest_unpinned_only() {
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());
        load_ok(&mut scheduler, "a", 10.0, 1000, port).await;
        let b = load_ok(&mut scheduler, "b", 10.0, 2000, port).await;
        load_ok(&mut scheduler, "c", 10.0, 3000, port).await;
        let pid_b = b.pid.expect("b pid");
        // Touching `a` makes `b` the least recently used.
        assert!(scheduler.touch("a", 4000));

        load_ok(&mut scheduler, "d", 10.0, 5000, port).await;

        assert_eq!(slot_ids(&mut scheduler), ["c", "a", "d"]);
        assert!(pid_gone(pid_b).await, "evicted pid {pid_b} must be reaped");

        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn pinned_oldest_is_skipped_by_eviction() {
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());
        load_ok(&mut scheduler, "a", 10.0, 1000, port).await;
        load_ok(&mut scheduler, "b", 10.0, 2000, port).await;
        load_ok(&mut scheduler, "c", 10.0, 3000, port).await;
        scheduler.pin("a", true).expect("pin a");

        load_ok(&mut scheduler, "d", 10.0, 5000, port).await;

        let slots = scheduler.list_slots();
        assert_eq!(
            slots
                .iter()
                .map(|slot| slot.id.as_str())
                .collect::<Vec<_>>(),
            ["a", "c", "d"]
        );
        assert!(slots.iter().find(|slot| slot.id == "a").expect("a").pinned);

        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn pinned_slots_block_allocation_without_eviction() {
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());
        load_ok(&mut scheduler, "a", 10.0, 1000, port).await;
        load_ok(&mut scheduler, "b", 10.0, 2000, port).await;
        scheduler.pin("a", true).expect("pin a");
        scheduler.pin("b", true).expect("pin b");

        let error = load_result(
            &mut scheduler,
            "c",
            20.0,
            3000,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect_err("pinned slots must block allocation");
        let RuntimeError::BudgetExceeded {
            needed_bytes,
            allocatable_bytes,
            used_bytes,
        } = error
        else {
            panic!("expected BudgetExceeded, got {error:?}");
        };
        assert_eq!(needed_bytes, 20 * GIB);
        assert_eq!(allocatable_bytes, 30 * GIB);
        assert_eq!(used_bytes, 20 * GIB);
        assert_eq!(slot_ids(&mut scheduler), ["a", "b"]);
        assert_eq!(scheduler.used_bytes(), 20 * GIB);

        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn pinned_block_is_atomic_no_partial_eviction() {
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());
        load_ok(&mut scheduler, "a", 10.0, 1000, port).await;
        load_ok(&mut scheduler, "b", 10.0, 2000, port).await;
        scheduler.pin("a", true).expect("pin a");

        // Evicting `b` still cannot fit 25 GiB next to pinned `a`
        // (10 + 25 > 30), so nothing may be evicted.
        let error = load_result(
            &mut scheduler,
            "c",
            25.0,
            3000,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect_err("pinned spike must block allocation");
        assert!(
            matches!(error, RuntimeError::BudgetExceeded { .. }),
            "got {error:?}"
        );
        assert_eq!(slot_ids(&mut scheduler), ["a", "b"]);

        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn need_exceeding_allocatable_is_rejected_immediately() {
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());

        let error = load_result(
            &mut scheduler,
            "huge",
            31.0,
            1000,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect_err("31 GiB cannot fit a 30 GiB budget");
        let RuntimeError::BudgetExceeded {
            needed_bytes,
            allocatable_bytes,
            used_bytes,
        } = error
        else {
            panic!("expected BudgetExceeded, got {error:?}");
        };
        assert_eq!(needed_bytes, 31 * GIB);
        assert_eq!(allocatable_bytes, 30 * GIB);
        assert_eq!(used_bytes, 0);
        assert_eq!(scheduler.list_slots().len(), 0);

        server.abort();
    }

    #[tokio::test]
    async fn ensure_loaded_is_idempotent_for_live_slot() {
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());
        let first = load_ok(&mut scheduler, "a", 10.0, 1000, port).await;
        let second = load_ok(&mut scheduler, "a", 10.0, 2000, port).await;

        assert_eq!(first.pid, second.pid, "second load must not respawn");
        assert_eq!(second.last_used_at_unix_ms, 2000);
        assert_eq!(scheduler.list_slots().len(), 1);
        assert_eq!(scheduler.used_bytes(), 10 * GIB);

        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[test]
    fn estimated_bytes_edges() {
        assert_eq!(estimated_bytes(0.5).expect("0.5 GiB"), GIB / 2);
        assert_eq!(estimated_bytes(10.0).expect("10 GiB"), 10 * GIB);
        assert_eq!(estimated_bytes(0.1).expect("0.1 GiB ceil"), 107_374_183);
        assert_eq!(
            SlotScheduler::estimated_bytes(0.5).expect("assoc 0.5 GiB"),
            GIB / 2
        );
        for bad in [
            0.0,
            -1.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            1.0e20,
        ] {
            let error = estimated_bytes(bad).expect_err("bad GiB must be rejected");
            assert!(
                matches!(error, RuntimeError::InvalidLaunch(_)),
                "{bad} got {error:?}"
            );
        }
    }

    #[tokio::test]
    async fn health_timeout_retains_no_slot_and_retry_succeeds() {
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());

        // Port 1 on loopback refuses connections; the fake child
        // (`sleep`) is killed and reaped by the supervisor.
        let error = load_result(
            &mut scheduler,
            "a",
            10.0,
            1000,
            1,
            Duration::from_millis(300),
        )
        .await
        .expect_err("closed health port must fail");
        assert!(
            matches!(&error, RuntimeError::HealthTimeout { url, .. } if url == "http://127.0.0.1:1/health"),
            "got {error:?}"
        );
        assert_eq!(scheduler.list_slots().len(), 0);
        assert_eq!(scheduler.used_bytes(), 0);

        let slot = load_ok(&mut scheduler, "a", 10.0, 2000, port).await;
        assert!(slot.pid.is_some());
        assert_eq!(scheduler.list_slots().len(), 1);

        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn unknown_slot_operations_and_unload_stops_child() {
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());

        assert!(!scheduler.touch("missing", 1000));
        let pin_error = scheduler.pin("missing", true).expect_err("pin unknown");
        assert!(
            matches!(&pin_error, RuntimeError::SlotNotFound { slot_id } if slot_id.as_str() == "missing"),
            "got {pin_error:?}"
        );
        assert!(!scheduler.unload("missing").await.expect("unload unknown"));

        let slot = load_ok(&mut scheduler, "a", 10.0, 1000, port).await;
        let pid = slot.pid.expect("pid");
        assert!(scheduler.unload("a").await.expect("unload a"));
        assert!(pid_gone(pid).await, "unloaded pid {pid} must be reaped");
        assert!(!scheduler.unload("a").await.expect("second unload"));
        assert_eq!(scheduler.used_bytes(), 0);

        server.abort();
    }

    #[tokio::test]
    async fn crashed_slot_is_pruned_and_budget_reusable() {
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());
        let slot = load_ok(&mut scheduler, "a", 10.0, 1000, port).await;
        let pid = slot.pid.expect("pid");

        let status = tokio::process::Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .status()
            .await
            .expect("kill child");
        assert!(status.success());

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while scheduler.used_bytes() != 0 {
            assert!(tokio::time::Instant::now() < deadline, "crash never pruned");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(scheduler.list_slots().len(), 0);

        load_ok(&mut scheduler, "a", 10.0, 2000, port).await;
        assert_eq!(scheduler.list_slots().len(), 1);

        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn invalid_inputs_and_tie_break_and_multi_eviction() {
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());

        // Blank id / negative now rejected before any spawn/prune churn.
        let good = recipe("a", 10.0);
        for (id, now_ms) in [("", 1000), ("has space", 1000), ("a", -1)] {
            let err = scheduler
                .ensure_loaded(
                    id,
                    &good,
                    PathBuf::from("/models/model.gguf"),
                    "127.0.0.1".to_string(),
                    port,
                    ExecutionMode::Native,
                    None,
                    now_ms,
                    Duration::from_secs(5),
                    Duration::from_millis(25),
                )
                .await
                .expect_err("invalid ensure_loaded input");
            assert!(
                matches!(err, RuntimeError::InvalidLaunch(_)),
                "{id}/{now_ms} gave {err:?}"
            );
        }
        assert_eq!(scheduler.list_slots().len(), 0);

        // Tie-break: equal last_used evicts lexicographically smallest id.
        load_ok(&mut scheduler, "b-slot", 10.0, 1000, port).await;
        load_ok(&mut scheduler, "a-slot", 10.0, 1000, port).await;
        // Invalid launch (bad recipe ram) evicts nothing.
        let bad = recipe("c", f64::NAN);
        let err = scheduler
            .ensure_loaded(
                "c",
                &bad,
                PathBuf::from("/models/model.gguf"),
                "127.0.0.1".to_string(),
                port,
                ExecutionMode::Native,
                None,
                2000,
                Duration::from_secs(5),
                Duration::from_millis(25),
            )
            .await
            .expect_err("NaN ram must fail");
        assert!(matches!(err, RuntimeError::InvalidLaunch(_)));
        assert_eq!(slot_ids(&mut scheduler), vec!["a-slot", "b-slot"]);

        // Multi-eviction: 30 GiB need == allocatable, with 20 used,
        // must evict BOTH 10 GiB slots (only exactly-fitting-need path).
        load_ok(&mut scheduler, "big", 30.0, 3000, port).await;
        assert_eq!(slot_ids(&mut scheduler), vec!["big"]);

        unload_all(&mut scheduler).await;
        server.abort();
    }
}
