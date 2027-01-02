//! Memory limits for the integrated scanner. The standalone node keeps its
//! own defaults. These are working-set budgets, not an OS memory limit.
use super::Settings;
use fullnode::FullnodeConfig;

pub(super) fn apply(host: &mut FullnodeConfig, settings: &mut Settings) -> sys::Rerr {
    let small = host.small_machine();
    settings.small_machine = small;
    // A reply owns all decoded transactions until application finishes. Keep
    // one reply at a time and independently bound cheap and dense blocks.
    let legal = mainnet::params::MAX_BLOCK_SIZE as u32 + 100;
    let (blocks, bytes) = if small {
        (192, legal)
    } else {
        (512, (3 << 20).max(legal))
    };
    host.limit_block_batches(1, blocks, bytes)?;
    if small {
        settings.batch = settings.batch.min(128);
        // Zero normally removes the user cap. This profile still has its own
        // ceiling and honors any stricter explicit limit.
        let mb = &mut settings.receipt_cache.max_memory_mb;
        if *mb == 0 || *mb > 8 {
            *mb = 8;
        }
        settings.object_cache.max_cache_bytes = settings.object_cache.max_cache_bytes.min(1 << 20);
    }
    Ok(())
}

/// Binary startup only, before the first LevelDB call or worker thread.
pub(super) fn init_process() {
    // Hascan opts in for both profiles. The standalone binary opts in only
    // on small machines. The native adapter serializes this with first open.
    #[cfg(all(target_os = "linux", feature = "leveldb"))]
    fullnode::configure_node_process();
    #[cfg(all(target_os = "linux", target_env = "gnu", not(feature = "leveldb")))]
    {
        // SAFETY: glibc accepts integer options. Bound independent per-thread
        // heaps and let large transient buffers go back to the kernel.
        unsafe {
            libc::mallopt(libc::M_ARENA_MAX, 2);
            libc::mallopt(libc::M_MMAP_THRESHOLD, 256 << 10);
            libc::mallopt(libc::M_TRIM_THRESHOLD, 256 << 10);
        }
    }
}
