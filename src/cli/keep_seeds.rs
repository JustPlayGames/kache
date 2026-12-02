//! `kache targets keep-seeds`: before checkouts are removed, keep the
//! compiler state their builds left for other checkouts to start from
//! ([`crate::incremental_policy::adopt_seeds`]).

use std::path::PathBuf;

use anyhow::Result;
use bytesize::ByteSize;

use crate::config::Config;

pub(crate) fn run(config: &Config, paths: &[PathBuf], json: bool) -> Result<()> {
    let mut rows = Vec::new();
    for path in paths {
        let checkout = std::path::absolute(path)?;
        let store = config.routed_for_path(&checkout);
        let adopted = crate::incremental_policy::adopt_seeds(
            &store.cache_dir,
            &checkout,
            config.seed_pool_max_size,
        )?;
        if !json {
            println!(
                "{}: kept {} units ({}) as seeds, {} replaced an older one, {} left; \
                 the pool holds {} of {} after {} older units ({}) went",
                checkout.display(),
                adopted.units,
                ByteSize(adopted.bytes),
                adopted.replaced,
                adopted.skipped,
                ByteSize(adopted.pool_bytes),
                ByteSize(config.seed_pool_max_size),
                adopted.evicted,
                ByteSize(adopted.evicted_bytes),
            );
        }
        rows.push(serde_json::json!({
            "path": checkout,
            "units": adopted.units,
            "bytes": adopted.bytes,
            "replaced": adopted.replaced,
            "skipped": adopted.skipped,
            "evicted": adopted.evicted,
            "evicted_bytes": adopted.evicted_bytes,
            "pool_bytes": adopted.pool_bytes,
            "pool_max_bytes": config.seed_pool_max_size,
        }));
    }
    if json {
        println!("{}", serde_json::Value::Array(rows));
    }
    Ok(())
}
