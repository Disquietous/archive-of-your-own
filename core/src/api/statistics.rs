//! The Statistics screen's figures (storage/statistics.rs): read what was
//! last calculated, or calculate afresh while reporting each step.
//! Nothing here touches the network.

use super::*;
use crate::storage::statistics::{self, LibraryStatistics};

/// Told about each step of a statistics calculation as it starts.
#[uniffi::export(callback_interface)]
pub trait StatisticsProgress: Send + Sync {
    /// `step` is 1-based; `label` says briefly what the step works out.
    fn step(&self, step: u32, total: u32, label: String);
}

#[uniffi::export]
impl AO3App {
    /// The library statistics as last calculated this run; None when
    /// they have not been calculated for the open library yet.
    pub fn library_statistics(&self) -> Option<LibraryStatistics> {
        statistics::cached().map(|held| (*held).clone())
    }

    /// Calculate the library statistics, replace the held ones and
    /// return them. Blocks until done: call it off the main thread.
    pub fn calculate_library_statistics(&self, progress: Box<dyn StatisticsProgress>) -> LibraryStatistics {
        let known: Vec<(String, String)> = self.sources.all().iter()
            .map(|s| (s.capabilities().id.clone(), s.capabilities().name.clone())).collect();
        let db_path = self.storage.blocking_lock().db_path().map(str::to_string);
        let calculated = statistics::calculate(
            db_path.as_deref(),
            &known,
            || self.storage.blocking_lock().statistics_works(),
            |step, total, label| progress.step(step, total, label.to_string()),
        );
        statistics::set_cached(Some(calculated.clone()));
        calculated
    }
}
