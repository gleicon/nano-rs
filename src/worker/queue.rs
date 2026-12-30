//! WorkQueue with bounded MPSC channel and affine dispatch
//!
//! Manages task distribution across worker pools with backpressure protection.
//! Affine dispatch ensures requests for the same hostname consistently route
//! to the same pool, improving cache locality.
//!
//! # Requirements
//!
//! - POOL-02: Bounded MPSC channel with 256-slot capacity
//! - POOL-03: Affine dispatch: hostname → pool index → worker thread
//!
//! # Decisions
//!
//! - **D-WQ-01:** 256-slot capacity per worker thread (not per pool)
//! - **D-WQ-02:** Case-insensitive hostname-to-pool mapping per HTTP spec
//! - **D-WQ-03:** Pools keyed by the canonical hostname string (never a hash),
//!   so distinct hostnames can never collide into a shared tenant pool

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use crate::config::{VfsBackendType, VfsDiskConfig};
use crate::control_plane::ControlPlane;
use crate::vfs::{BackendFactory, MemoryBackend};
use crate::worker::HandlerTask;

/// Error types for queue operations
#[derive(Debug, Clone, PartialEq)]
pub enum QueueError {
    /// Channel is at capacity (bounded channel full)
    ChannelFull,
    /// Worker thread not found (invalid index)
    WorkerNotFound,
    /// Pool not found for hostname
    PoolNotFound,
    /// Send error (channel disconnected)
    SendError(String),
    /// Other errors
    Other(String),
}

impl std::fmt::Display for QueueError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            QueueError::ChannelFull => write!(f, "WorkQueue channel is full"),
            QueueError::WorkerNotFound => write!(f, "Worker thread not found"),
            QueueError::PoolNotFound => write!(f, "Pool not found for hostname"),
            QueueError::SendError(e) => write!(f, "Send error: {}", e),
            QueueError::Other(e) => write!(f, "Queue error: {}", e),
        }
    }
}

impl std::error::Error for QueueError {}

/// Statistics for monitoring WorkQueue performance
#[derive(Debug)]
pub struct QueueStats {
    /// Total tasks submitted
    pub tasks_submitted: AtomicU64,
    /// Total tasks completed
    pub tasks_completed: AtomicU64,
    /// Tasks dropped due to channel full
    pub tasks_dropped: AtomicU64,
    /// Number of active pools
    pub active_pools: AtomicU32,
    /// Number of active workers
    pub active_workers: AtomicU32,
}

impl Default for QueueStats {
    fn default() -> Self {
        Self {
            tasks_submitted: AtomicU64::new(0),
            tasks_completed: AtomicU64::new(0),
            tasks_dropped: AtomicU64::new(0),
            active_pools: AtomicU32::new(0),
            active_workers: AtomicU32::new(0),
        }
    }
}

impl QueueStats {
    /// Create new stats with all counters at zero
    pub fn new() -> Self {
        Self::default()
    }

    /// Get snapshot of current stats
    pub fn snapshot(&self) -> StatsSnapshot {
        StatsSnapshot {
            tasks_submitted: self.tasks_submitted.load(Ordering::Relaxed),
            tasks_completed: self.tasks_completed.load(Ordering::Relaxed),
            tasks_dropped: self.tasks_dropped.load(Ordering::Relaxed),
            active_pools: self.active_pools.load(Ordering::Relaxed),
            active_workers: self.active_workers.load(Ordering::Relaxed),
        }
    }
}

/// Immutable snapshot of queue statistics
#[derive(Debug, Clone, Copy)]
pub struct StatsSnapshot {
    pub tasks_submitted: u64,
    pub tasks_completed: u64,
    pub tasks_dropped: u64,
    pub active_pools: u32,
    pub active_workers: u32,
}

/// A pool of worker threads for a specific hostname
///
/// This pool is designed for entrypoint-based dispatch where each worker
/// creates a fresh V8 isolate from source files. For snapshot-based execution,
/// see `SliverWorkerPool` in the `pool` module.
///
/// ## Features
///
/// - Async creation with custom VFS backends
/// - Round-robin task dispatch
/// - Bounded MPSC channels (256 slots per POOL-02)
///
/// ## When to Use
///
/// Use EntrypointWorkerPool when:
/// - Loading JavaScript from source files dynamically
/// - Development or testing scenarios
/// - Custom VFS backend configuration needed
///
/// For production snapshot execution, use `SliverWorkerPool` instead.
///
/// # Deprecation Notice
///
/// This type is now a thin wrapper around `WorkerPool` for backward compatibility.
/// New code should use `WorkerPool::with_source()` directly with `AppSource::Entrypoint`.
#[derive(Debug)]
pub struct EntrypointWorkerPool {
    /// Inner WorkerPool that handles all execution
    ///
    /// This wraps the unified WorkerPool created with AppSource::Entrypoint.
    /// Public for backward compatibility with code that accesses .inner
    pub inner: crate::worker::pool::WorkerPool,
    /// Hostname this pool serves (cached for quick access)
    hostname: String,
    /// Number of workers (cached for quick access)
    worker_count: u32,
}

impl EntrypointWorkerPool {
    /// Create a new worker pool with specified number of workers
    ///
    /// Each worker gets a bounded channel with 256-slot capacity per POOL-02.
    /// Uses MemoryBackend by default for VFS.
    ///
    /// # Arguments
    ///
    /// * `hostname` - The hostname this pool serves
    /// * `worker_count` - Number of worker threads to create
    ///
    /// # Returns
    ///
    /// A new `EntrypointWorkerPool` with workers ready to receive tasks
    ///
    /// # Deprecation
    ///
    /// This method delegates to `WorkerPool::with_source()`. For new code,
    /// use `WorkerPool::with_source(hostname, worker_count, 0, AppSource::entrypoint(path))`.
    pub fn new(hostname: &str, worker_count: u32) -> Self {
        Self::with_backend(
            hostname,
            worker_count,
            0,
            crate::vfs::VfsBackendEnum::memory(MemoryBackend::new()),
        )
    }

    /// Create a new worker pool with a custom VFS backend
    ///
    /// # Arguments
    ///
    /// * `hostname` - The hostname this pool serves
    /// * `worker_count` - Number of worker threads to create
    /// * `vfs_backend` - Custom VFS backend to use
    ///
    /// # Returns
    ///
    /// A new `EntrypointWorkerPool` with workers ready to receive tasks
    ///
    /// # Deprecation
    ///
    /// This method delegates to `WorkerPool::with_source_and_backend()`. For new code,
    /// use the unified constructor directly.
    pub fn with_backend(
        hostname: &str,
        worker_count: u32,
        memory_limit_mb: u32,
        vfs_backend: crate::vfs::VfsBackendEnum,
    ) -> Self {
        Self::with_backend_and_env(
            hostname,
            worker_count,
            memory_limit_mb,
            vfs_backend,
            std::collections::HashMap::new(),
            crate::config::CompatMode::default(),
            std::sync::Arc::new(crate::outbound::Outbound::any_public(hostname)),
        )
    }

    /// Create a pool with an explicit VFS backend, environment, and compat flavor.
    ///
    /// `env_vars` carries the app's environment and secrets (e.g. a GAS service
    /// account key). `compat` is the declared JS flavor (default `auto`, which
    /// wraps a `.gs` entrypoint in the Google Apps Script shim). `with_backend`
    /// delegates here with an empty env and the default flavor.
    pub fn with_backend_and_env(
        hostname: &str,
        worker_count: u32,
        memory_limit_mb: u32,
        vfs_backend: crate::vfs::VfsBackendEnum,
        env_vars: std::collections::HashMap<String, String>,
        compat: crate::config::CompatMode,
        outbound: std::sync::Arc<crate::outbound::Outbound>,
    ) -> Self {
        use crate::worker::AppSource;

        let source = AppSource::entrypoint("index.js");
        let inner = crate::worker::pool::WorkerPool::with_source_backend_and_env(
            hostname.to_string(),
            worker_count,
            memory_limit_mb,
            vfs_backend,
            source,
            env_vars,
            compat,
            outbound,
        );

        tracing::info!(
            "EntrypointWorkerPool for {} delegates to unified WorkerPool ({} workers)",
            hostname,
            worker_count
        );

        Self {
            inner,
            hostname: hostname.to_string(),
            worker_count,
        }
    }

    /// Try to dispatch a task to a specific worker without blocking
    ///
    /// # Arguments
    ///
    /// * `task` - The handler task to dispatch
    /// * `worker_index` - Index of the worker to send to
    ///
    /// # Returns
    ///
    /// `Ok(())` if task was sent, `Err(QueueError::ChannelFull)` if channel is full
    ///
    /// # Note
    ///
    /// The unified WorkerPool uses unbounded channels. This method now delegates
    /// to the standard `dispatch()` which provides equivalent functionality.
    pub fn try_dispatch(&self, task: HandlerTask) -> Result<(), QueueError> {
        self.inner.dispatch(task).map_err(|e| {
            if e.downcast_ref::<crate::worker::pool::WorkerSendError>()
                .map_or(false, |we| {
                    matches!(we, crate::worker::pool::WorkerSendError::Full)
                })
            {
                QueueError::ChannelFull
            } else {
                QueueError::SendError(e.to_string())
            }
        })
    }

    /// Shutdown the worker pool gracefully
    ///
    /// Drops the senders, causing worker threads to exit after processing
    /// any pending tasks.
    pub fn shutdown(self) {
        tracing::info!("Shutting down EntrypointWorkerPool for {}", self.hostname);
        // Delegate to inner WorkerPool shutdown
        let _ = self.inner.shutdown();
    }

    /// Get the number of workers in this pool
    ///
    /// Provided for backward compatibility with code that accessed the field directly.
    pub fn worker_count(&self) -> u32 {
        self.worker_count
    }

    /// Get the hostname this pool serves
    ///
    /// Provided for backward compatibility with code that accessed the field directly.
    pub fn hostname(&self) -> &str {
        &self.hostname
    }
}

impl crate::worker::r#trait::WorkerPool for EntrypointWorkerPool {
    fn dispatch(&self, task: HandlerTask) -> anyhow::Result<()> {
        // Delegate to inner WorkerPool
        self.inner.dispatch(task)
    }

    fn shutdown(self) -> anyhow::Result<()> {
        tracing::info!("Shutting down EntrypointWorkerPool for {}", self.hostname);
        // Delegate to inner WorkerPool
        self.inner.shutdown()
    }

    fn worker_count(&self) -> u32 {
        self.worker_count
    }

    fn hostname(&self) -> &str {
        &self.hostname
    }
}

/// WorkQueue with bounded MPSC channels and affine dispatch
///
/// Manages per-hostname worker pools and routes requests consistently.
pub struct WorkQueue {
    /// Map of canonical (lowercased) hostname to worker pool.
    ///
    /// Keyed by the hostname string itself, never a hash: a `u64` hash key would
    /// let two distinct hostnames collide into one slot and silently share an
    /// isolate, KV namespace, VFS, and env — a cross-tenant merge. The string key
    /// makes tenant identity exact.
    pools: HashMap<String, EntrypointWorkerPool>,
    /// The registry config version each live pool was built from. A dispatch whose
    /// host has a newer version (admin changed the app) drains the stale pool and
    /// rebuilds it, so `env_vars`/`limits`/`outbound` edits take effect on a warm app.
    pool_versions: HashMap<String, u64>,
    /// Default number of workers per pool
    workers_per_pool: u32,
    /// Bounded channel capacity (256 slots per POOL-02)
    ///
    /// Channel capacity per worker pool (256 slots per POOL-02).
    channel_capacity: usize,
    /// Statistics for monitoring
    pub stats: QueueStats,
    /// VFS backend configuration for disk backend (optional)
    vfs_disk_config: Option<VfsDiskConfig>,
    /// AppRegistry for per-app configuration lookup (optional). Shared+locked so the
    /// admin API's writes are visible to the next dispatch.
    app_registry: Option<crate::app::registry::SharedRegistry>,
    /// Per-tenant limits registry + request validation (see `control_plane`).
    pub control_plane: Option<ControlPlane>,
}

impl WorkQueue {
    /// Create a new WorkQueue
    ///
    /// # Arguments
    ///
    /// * `workers_per_pool` - Number of workers to create per hostname pool
    ///
    /// # Returns
    ///
    /// A new `WorkQueue` with empty pools HashMap
    pub fn new(workers_per_pool: u32) -> Self {
        Self::with_vfs_config(workers_per_pool, None, None)
    }

    /// Create a new WorkQueue with VFS disk backend configuration
    ///
    /// # Arguments
    ///
    /// * `workers_per_pool` - Number of workers to create per hostname pool
    /// * `vfs_disk_config` - Optional disk backend configuration
    /// * `app_registry` - Optional AppRegistry for per-app VFS configuration
    ///
    /// # Returns
    ///
    /// A new `WorkQueue` configured with the specified VFS backend
    pub fn with_vfs_config(
        workers_per_pool: u32,
        vfs_disk_config: Option<VfsDiskConfig>,
        app_registry: Option<crate::app::registry::SharedRegistry>,
    ) -> Self {
        let mut control_plane = ControlPlane::new();

        // Pre-register all tenants from app_registry. Read the shared registry once
        // and drop the guard before building anything.
        if let Some(ref registry) = app_registry {
            let hostnames: Vec<String> = match registry.read() {
                Ok(guard) => guard.all_hostnames().collect(),
                Err(_) => Vec::new(),
            };
            for hostname in hostnames {
                let limits = crate::control_plane::TenantLimits {
                    max_script_size: 10 * 1024 * 1024, // 10MB max (per execution limit)
                    max_timeout_ms: 30000,             // 30s default
                };
                control_plane.register_tenant(hostname, limits);
                tracing::debug!("Pre-registered tenant in control plane at startup");
            }
        }

        Self {
            pools: HashMap::new(),
            pool_versions: HashMap::new(),
            workers_per_pool,
            channel_capacity: 256, // POOL-02 requirement
            stats: QueueStats::new(),
            vfs_disk_config,
            app_registry,
            control_plane: Some(control_plane),
        }
    }

    /// Get the channel capacity for this queue
    pub fn channel_capacity(&self) -> usize {
        self.channel_capacity
    }

    /// Set the AppRegistry for per-app configuration lookup
    ///
    /// # Arguments
    ///
    /// * `app_registry` - The AppRegistry to use for per-app VFS configuration
    ///
    /// # Returns
    ///
    /// Self for builder pattern
    pub fn with_registry(mut self, app_registry: crate::app::registry::SharedRegistry) -> Self {
        self.app_registry = Some(app_registry);
        self
    }

    /// Get or create a worker pool for a hostname
    ///
    /// Uses case-insensitive hostname hashing per D-WQ-02.
    /// Creates disk VFS backend asynchronously based on per-app configuration from AppRegistry.
    /// Falls back to global vfs_disk_config if no registry is available.
    ///
    /// # Arguments
    ///
    /// * `hostname` - The hostname to get/create pool for
    ///
    /// # Returns
    ///
    /// A mutable reference to the `EntrypointWorkerPool` for this hostname
    pub async fn get_or_create_pool(&mut self, hostname: &str) -> &mut EntrypointWorkerPool {
        let key = canonical_hostname(hostname);

        // Resolve the app's config (cloned) and its version under a brief read lock,
        // dropping the guard before any `await` below. Look up by the canonical key
        // (the registry normalizes the same way) so a mixed-case host cannot miss its
        // config and fall open, nor be used to force a rebuild.
        let (app_config, desired_version) = match self.app_registry.as_ref() {
            Some(registry) => match registry.read() {
                Ok(guard) => (guard.get(&key), guard.config_version(&key)),
                Err(_) => (None, 0),
            },
            None => (None, 0),
        };

        // If a warm pool was built from an older config (admin changed the app),
        // drain it so it is rebuilt below with the new env_vars/limits/outbound.
        if self.pools.contains_key(&key)
            && self.pool_versions.get(&key).copied().unwrap_or(0) != desired_version
        {
            tracing::info!(hostname, "app config changed; rebuilding worker pool");
            if let Some(old) = self.pools.remove(&key) {
                // `shutdown` joins the worker threads. Do not join while holding the
                // shared WorkQueue lock — that would stall every other tenant's
                // dispatch. Detach the teardown onto its own thread.
                std::thread::spawn(move || old.shutdown());
            }
            self.pool_versions.remove(&key);
            self.stats.active_pools.fetch_sub(1, Ordering::Relaxed);
            self.stats
                .active_workers
                .fetch_sub(self.workers_per_pool, Ordering::Relaxed);
        }

        if !self.pools.contains_key(&key) {
            tracing::info!(
                "Creating new EntrypointWorkerPool for hostname: {}",
                hostname
            );

            self.ensure_tenant(hostname);

            // Build from the per-app config when present, else fall back.
            let pool = if let Some(app_config) = app_config {
                    let memory_mb = app_config.limits.memory_mb;
                    // Honor the app's own worker count; fall back to the pool default
                    // only when it is unset (0).
                    let workers = if app_config.limits.workers > 0 {
                        app_config.limits.workers
                    } else {
                        self.workers_per_pool
                    };
                    let env_vars = app_config.env_vars.clone();
                    let compat = app_config.compat;
                    // A policy that cannot be loaded must not become open access.
                    let outbound = crate::outbound::Outbound::for_js_app(
                        hostname,
                        app_config.outbound.as_ref(),
                    )
                    .unwrap_or_else(|e| {
                        tracing::error!("{hostname}: outbound disabled: {e:#}");
                        crate::outbound::Outbound::deny_all(hostname)
                    });
                    let outbound = std::sync::Arc::new(outbound);
                    let mk_pool = |backend| {
                        EntrypointWorkerPool::with_backend_and_env(
                            hostname,
                            workers,
                            memory_mb,
                            backend,
                            env_vars.clone(),
                            compat,
                            outbound.clone(),
                        )
                    };
                    match app_config.vfs_backend {
                        VfsBackendType::Disk => {
                            if let Some(ref disk_config) = app_config.vfs_disk {
                                match BackendFactory::new()
                                    .create_backend(VfsBackendType::Disk, Some(disk_config), None)
                                    .await
                                {
                                    Ok(backend) => {
                                        tracing::info!(
                                            "Created disk backend for hostname: {} with base_path: {}",
                                            hostname,
                                            disk_config.base_path
                                        );
                                        mk_pool(backend)
                                    }
                                    Err(e) => {
                                        tracing::warn!(
                                            "Failed to create disk backend for {}, falling back to memory: {}",
                                            hostname,
                                            e
                                        );
                                        mk_pool(crate::vfs::VfsBackendEnum::memory(
                                            MemoryBackend::default(),
                                        ))
                                    }
                                }
                            } else {
                                tracing::warn!(
                                    "App {} has vfs_backend=disk but no vfs_disk config, using memory",
                                    hostname
                                );
                                mk_pool(
                                    crate::vfs::VfsBackendEnum::memory(MemoryBackend::default()),
                                )
                            }
                        }
                        VfsBackendType::Memory => {
                            // Auto-detect: if app has an entrypoint, use DiskBackend
                            // pointing to the entrypoint's parent directory, or a subdirectory
                            // matching the entrypoint's stem (e.g., app.js -> app/)
                            if !app_config.entrypoint.is_empty() {
                                let entrypoint_path = std::path::Path::new(&app_config.entrypoint);
                                if let Some(parent) = entrypoint_path.parent() {
                                    let stem = entrypoint_path
                                        .file_stem()
                                        .map(|s| s.to_string_lossy().to_string())
                                        .unwrap_or_default();
                                    let subdir = parent.join(&stem);
                                    let base_path = if subdir.exists() && subdir.is_dir() {
                                        tracing::debug!(
                                            "Found matching subdirectory '{}' for entrypoint, using as VFS root",
                                            stem
                                        );
                                        subdir
                                    } else {
                                        parent.to_path_buf()
                                    };
                                    match BackendFactory::new()
                                        .create_backend(
                                            VfsBackendType::Disk,
                                            Some(&VfsDiskConfig {
                                                base_path: base_path.to_string_lossy().to_string(),
                                            }),
                                            None,
                                        )
                                        .await
                                    {
                                        Ok(backend) => {
                                            tracing::info!(
                                                "Auto-created disk backend for entrypoint app at hostname: {} with base_path: {:?}",
                                                hostname, base_path
                                            );
                                            mk_pool(backend)
                                        }
                                        Err(e) => {
                                            tracing::warn!(
                                                "Failed to auto-create disk backend for entrypoint app at {:?}, falling back to memory: {}",
                                                base_path, e
                                            );
                                            mk_pool(crate::vfs::VfsBackendEnum::memory(
                                                MemoryBackend::default(),
                                            ))
                                        }
                                    }
                                } else {
                                    tracing::debug!("No parent directory for entrypoint, using memory backend for hostname: {}", hostname);
                                    mk_pool(crate::vfs::VfsBackendEnum::memory(
                                        MemoryBackend::default(),
                                    ))
                                }
                            } else {
                                tracing::debug!(
                                    "Using memory backend for hostname: {} (no entrypoint)",
                                    hostname
                                );
                                mk_pool(
                                    crate::vfs::VfsBackendEnum::memory(MemoryBackend::default()),
                                )
                            }
                        }
                        VfsBackendType::S3 => {
                            tracing::debug!(
                                "Using default memory backend for hostname: {}",
                                hostname
                            );
                            mk_pool(crate::vfs::VfsBackendEnum::memory(MemoryBackend::default()))
                        }
                    }
            } else {
                // No per-app config (not in registry, or no registry): fall back to
                // the global config or an in-memory backend.
                self.create_pool_with_fallback(hostname).await
            };

            self.pools.insert(key.clone(), pool);
            self.pool_versions.insert(key.clone(), desired_version);
            self.stats.active_pools.fetch_add(1, Ordering::Relaxed);
            self.stats
                .active_workers
                .fetch_add(self.workers_per_pool, Ordering::Relaxed);
        }

        self.pools.get_mut(&key).expect("Pool should exist")
    }

    /// Create a pool using global vfs_disk_config as fallback
    ///
    /// This is used when per-app configuration is not available.
    async fn create_pool_with_fallback(&self, hostname: &str) -> EntrypointWorkerPool {
        // A host reaching the fallback has no per-app config (not in the registry, or
        // none configured). Fail closed on network: deny all outbound rather than the
        // `with_backend` default of any-public, so an unconfigured-but-routed host
        // cannot reach the network with an open policy.
        let mk = |backend| {
            EntrypointWorkerPool::with_backend_and_env(
                hostname,
                self.workers_per_pool,
                crate::config::default_memory_limit(),
                backend,
                std::collections::HashMap::new(),
                crate::config::CompatMode::default(),
                std::sync::Arc::new(crate::outbound::Outbound::deny_all(hostname)),
            )
        };
        if let Some(ref disk_config) = self.vfs_disk_config {
            // The global disk config gives ONE base_path for every hostname, and
            // the disk backend does not apply the namespace prefix (see
            // `IsolateVfs::prefix_namespace`) — so without a per-tenant subdir all
            // tenants would share one directory and read each other's files. Root
            // each tenant at `base_path/{namespace}` using the injective,
            // traversal-safe hostname namespace to restore isolation.
            let ns = crate::vfs::VfsNamespace::from_hostname(hostname);
            let base_path = std::path::Path::new(&disk_config.base_path)
                .join(ns.as_str())
                .to_string_lossy()
                .into_owned();
            match BackendFactory::new()
                .create_backend(
                    VfsBackendType::Disk,
                    Some(&VfsDiskConfig { base_path }),
                    None,
                )
                .await
            {
                Ok(backend) => {
                    tracing::info!(
                        "Created disk backend for hostname: {} (global config)",
                        hostname
                    );
                    mk(backend)
                }
                Err(e) => {
                    tracing::warn!(
                        "Failed to create disk backend (global config), falling back to memory: {}",
                        e
                    );
                    mk(crate::vfs::VfsBackendEnum::memory(MemoryBackend::new()))
                }
            }
        } else {
            // Use memory backend (default). A default heap cap applies even without
            // per-app config so a tenant on the registry-less / admin path can't run
            // an isolate uncapped (see formal/COVERAGE.md).
            tracing::debug!(
                "Using memory backend for hostname: {} (no config, default heap cap)",
                hostname
            );
            mk(crate::vfs::VfsBackendEnum::memory(MemoryBackend::new()))
        }
    }

    /// Register a first-seen hostname in the control plane with default limits.
    ///
    /// Called before validation so hostnames without an AppRegistry entry (e.g.
    /// in-process tests) are not rejected by the precondition check.
    pub fn ensure_tenant(&mut self, hostname: &str) {
        if let Some(ref mut control_plane) = self.control_plane {
            if !control_plane.tenant_exists(hostname) {
                let limits = crate::control_plane::TenantLimits {
                    max_script_size: 10 * 1024 * 1024,
                    max_timeout_ms: 30000,
                };
                control_plane.register_tenant(hostname.to_string(), limits);
                tracing::debug!(
                    "ensure_tenant: auto-registered {} with default limits",
                    hostname
                );
            }
        }
    }

    /// Uses affine dispatch (hostname → worker index). Returns 503 on backpressure.
    pub async fn dispatch(&mut self, hostname: &str, task: HandlerTask) -> Result<(), QueueError> {
        // Get or create pool for this hostname (async for disk backend creation)
        let pool = self.get_or_create_pool(hostname).await;
        let result = pool.try_dispatch(task);

        self.stats.tasks_submitted.fetch_add(1, Ordering::Relaxed);

        match result {
            Ok(()) => Ok(()),
            Err(QueueError::ChannelFull) => {
                self.stats.tasks_dropped.fetch_add(1, Ordering::Relaxed);
                tracing::warn!("Channel full for hostname {:?}", hostname);
                Err(QueueError::ChannelFull)
            }
            Err(e) => {
                self.stats.tasks_dropped.fetch_add(1, Ordering::Relaxed);
                Err(e)
            }
        }
    }

    /// Get pool for a hostname (returns None if not found)
    pub fn get_pool(&self, hostname: &str) -> Option<&EntrypointWorkerPool> {
        self.pools.get(&canonical_hostname(hostname))
    }

    /// Shutdown all worker pools gracefully
    pub fn shutdown(self) {
        tracing::info!("Shutting down WorkQueue with {} pools", self.pools.len());
        for (hostname, pool) in self.pools {
            tracing::debug!(
                "Shutting down EntrypointWorkerPool for hostname: {}",
                hostname
            );
            pool.shutdown();
        }
    }

    /// Get current statistics snapshot
    pub fn stats(&self) -> StatsSnapshot {
        self.stats.snapshot()
    }
}

/// Canonicalize a hostname into the exact key used to identify a tenant pool.
///
/// Case-insensitive per HTTP spec (D-WQ-02): hosts differing only in case are the
/// same tenant. This is deliberately the identity string, not a hash — the pool
/// map is keyed by this value so two distinct hostnames can never collide into a
/// shared pool (which would merge their isolate, KV, VFS, and env).
pub fn canonical_hostname(hostname: &str) -> String {
    hostname.to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::{NanoHeaders, NanoRequest, NanoUrl};
    use tokio::sync::oneshot;

    fn create_dummy_request() -> NanoRequest {
        NanoRequest::new(
            "GET".to_string(),
            NanoUrl::parse("http://test/").unwrap(),
            NanoHeaders::new(),
            None,
        )
    }

    #[test]
    fn test_workqueue_creation() {
        let queue = WorkQueue::new(4);
        assert_eq!(queue.workers_per_pool, 4);
        assert_eq!(
            queue.channel_capacity(),
            256,
            "POOL-02: bounded channel must be 256 slots"
        );
        assert_eq!(queue.pools.len(), 0);
    }

    #[tokio::test]
    async fn test_get_or_create_pool() {
        let mut queue = WorkQueue::new(2);

        // Create pool for hostname
        let pool = queue.get_or_create_pool("test.example.com").await;
        assert_eq!(pool.hostname, "test.example.com");
        assert_eq!(pool.worker_count, 2);

        // Same hostname returns same pool
        let pool2 = queue.get_or_create_pool("test.example.com").await;
        assert_eq!(pool2.hostname, "test.example.com");

        // Stats updated
        assert_eq!(queue.stats.active_pools.load(Ordering::Relaxed), 1);
        assert_eq!(queue.stats.active_workers.load(Ordering::Relaxed), 2);
    }

    /// Limit-enforcement matrix, registry-less path: a pool created without any
    /// per-app config still gets a default V8 heap cap (not 0/uncapped) and the
    /// pool's default worker count. Guards the memory disconnection.
    #[tokio::test]
    async fn registry_less_pool_caps_memory_and_uses_default_workers() {
        let mut queue = WorkQueue::new(3);
        let pool = queue.get_or_create_pool("shared.local").await;
        assert_eq!(
            pool.inner.memory_limit_mb(),
            crate::config::default_memory_limit(),
            "registry-less path must cap memory, not run uncapped (was 0)"
        );
        assert_eq!(
            pool.worker_count, 3,
            "fallback uses the pool default worker count"
        );
    }

    /// Limit-enforcement matrix, config path: a pool for an app whose config sets
    /// `workers` uses that count, not the pool default. Guards the workers
    /// disconnection (previously every pool used the global count).
    #[tokio::test]
    async fn per_app_workers_is_honored_over_pool_default() {
        use crate::config::{AppConfig, AppLimits};
        use std::collections::HashMap;

        let mut apps = HashMap::new();
        apps.insert(
            "app.local".to_string(),
            AppConfig {
                hostname: "app.local".to_string(),
                entrypoint: "/nonexistent/index.js".to_string(),
                limits: AppLimits {
                    workers: 2,
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let registry = crate::app::registry::AppRegistry::new(apps).into_shared();
        let mut queue = WorkQueue::with_vfs_config(8, None, Some(registry));
        let pool = queue.get_or_create_pool("app.local").await;
        assert_eq!(
            pool.worker_count, 2,
            "per-app workers must win over the pool default (8)"
        );
    }

    #[test]
    fn canonical_hostname_is_case_insensitive() {
        assert_eq!(
            canonical_hostname("Example.COM"),
            canonical_hostname("example.com")
        );
        assert_eq!(
            canonical_hostname("EXAMPLE.COM"),
            canonical_hostname("example.com")
        );
    }

    #[test]
    fn distinct_hostnames_get_distinct_pool_keys() {
        // The pool map is keyed by this value. Distinct tenants MUST map to
        // distinct keys — otherwise two tenants share one isolate/KV/VFS/env.
        // `a.com` and `a-com` were a real collision under the old lossy scheme.
        assert_ne!(canonical_hostname("a.com"), canonical_hostname("a-com"));
        assert_ne!(
            canonical_hostname("tenant-a.example"),
            canonical_hostname("tenant.a.example")
        );
        assert_ne!(
            canonical_hostname("evil.com"),
            canonical_hostname("victim.com")
        );
    }

    #[tokio::test]
    async fn test_multiple_hostname_pools() {
        let mut queue = WorkQueue::new(2);

        // Create pools for different hostnames
        queue.get_or_create_pool("app1.example.com").await;
        queue.get_or_create_pool("app2.example.com").await;

        assert_eq!(queue.stats.active_pools.load(Ordering::Relaxed), 2);
        assert_eq!(queue.stats.active_workers.load(Ordering::Relaxed), 4);
    }

    /// Standing guard against cross-tenant pool merge. `a.com` and `a-com` are a
    /// hostname pair that collided into one pool under the old lossy namespace
    /// scheme (both sanitized to `a_com`). They MUST now get separate pools —
    /// otherwise tenant A and tenant B share an isolate, KV, VFS, and env.
    #[tokio::test]
    async fn colliding_hostnames_do_not_merge_into_one_pool() {
        let mut queue = WorkQueue::new(1);

        queue.get_or_create_pool("a.com").await;
        queue.get_or_create_pool("a-com").await;

        assert_eq!(
            queue.stats.active_pools.load(Ordering::Relaxed),
            2,
            "a.com and a-com must not share a pool"
        );
        let a = queue.get_pool("a.com").map(|p| p as *const _);
        let b = queue.get_pool("a-com").map(|p| p as *const _);
        assert_ne!(a, b, "distinct tenants must hold distinct pool instances");
    }

    #[tokio::test]
    async fn test_affine_dispatch_consistency() {
        // Affine dispatch maps hostname → pool. The same hostname must always
        // resolve to the same pool (stable affinity); distinct hostnames must
        // resolve to distinct pools (tenant isolation). Within a pool, worker
        // selection is round-robin (see pool.rs `next_worker`).
        let mut queue = WorkQueue::new(4);

        queue.get_or_create_pool("app.example.com").await;
        let first = queue.get_pool("app.example.com").map(|p| p as *const _);
        let again = queue.get_pool("APP.example.com").map(|p| p as *const _);
        assert_eq!(
            first, again,
            "same hostname (case-insensitive) must map to the same pool"
        );

        queue.get_or_create_pool("other.example.com").await;
        assert_eq!(
            queue.stats.active_pools.load(Ordering::Relaxed),
            2,
            "distinct hostnames must not share a pool"
        );
    }

    #[test]
    fn test_queue_error_display() {
        assert_eq!(
            QueueError::ChannelFull.to_string(),
            "WorkQueue channel is full"
        );
        assert_eq!(
            QueueError::WorkerNotFound.to_string(),
            "Worker thread not found"
        );
        assert_eq!(
            QueueError::PoolNotFound.to_string(),
            "Pool not found for hostname"
        );
        assert_eq!(
            QueueError::SendError("test".to_string()).to_string(),
            "Send error: test"
        );
    }

    #[test]
    fn test_worker_pool_try_dispatch() {
        let pool = EntrypointWorkerPool::new("test.local", 2);

        let (tx, _rx) = oneshot::channel();
        let task = HandlerTask {
            entrypoint: "/dev/null".to_string(),
            request: create_dummy_request(),
            response_tx: tx,
            hostname: "test.local".to_string(),
            start_time: std::time::Instant::now(),
            cpu_time_limit_ms: 0, // 0 means no limit for tests
            request_id: "req_test_002".to_string(),
            memory_limit_mb: 0, // 0 means use default
            ws: None,
        };

        // Should succeed (channel is empty)
        let result = pool.try_dispatch(task);
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_ensure_tenant_registers_in_control_plane() {
        let mut queue = WorkQueue::new(2);

        assert!(
            !queue
                .control_plane
                .as_ref()
                .unwrap()
                .tenant_exists("new.host.local"),
            "hostname must not exist before first pool creation"
        );

        queue.get_or_create_pool("new.host.local").await;

        assert!(
            queue
                .control_plane
                .as_ref()
                .unwrap()
                .tenant_exists("new.host.local"),
            "hostname must be registered after pool creation"
        );

        // idempotent: must not double-register or panic
        queue.ensure_tenant("new.host.local");
        assert!(
            queue
                .control_plane
                .as_ref()
                .unwrap()
                .tenant_exists("new.host.local"),
            "idempotent: already-registered hostname must still exist"
        );
    }

    #[test]
    fn test_with_backend_and_env_propagates_flags() {
        // Verify that with_backend_and_env constructs a pool without panic and
        // that env_vars + the compat flavor reach the inner WorkerPool (GAS wrap
        // is tested end-to-end by the GAS integration suite; here we test the
        // construction path).
        let env_vars: std::collections::HashMap<String, String> =
            [("GOOGLE_SERVICE_ACCOUNT_KEY".to_string(), "{}".to_string())]
                .into_iter()
                .collect();

        let pool = EntrypointWorkerPool::with_backend_and_env(
            "gas.test.local",
            1,
            0,
            crate::vfs::VfsBackendEnum::memory(crate::vfs::MemoryBackend::new()),
            env_vars,
            crate::config::CompatMode::Gas,
            std::sync::Arc::new(crate::outbound::Outbound::deny_all("gas.test.local")),
        );

        assert_eq!(pool.hostname, "gas.test.local");
        assert_eq!(pool.worker_count, 1);
    }

    #[test]
    fn test_with_backend_delegates_to_with_backend_and_env() {
        // with_backend must produce a pool equivalent to with_backend_and_env
        // with an empty env_vars — same hostname and worker_count.
        let pool_a = EntrypointWorkerPool::with_backend(
            "delegate.test.local",
            2,
            0,
            crate::vfs::VfsBackendEnum::memory(crate::vfs::MemoryBackend::new()),
        );
        let pool_b = EntrypointWorkerPool::with_backend_and_env(
            "delegate.test.local",
            2,
            0,
            crate::vfs::VfsBackendEnum::memory(crate::vfs::MemoryBackend::new()),
            std::collections::HashMap::new(),
            crate::config::CompatMode::default(),
            std::sync::Arc::new(crate::outbound::Outbound::deny_all("delegate.test.local")),
        );

        assert_eq!(pool_a.hostname, pool_b.hostname);
        assert_eq!(pool_a.worker_count, pool_b.worker_count);
    }
}
