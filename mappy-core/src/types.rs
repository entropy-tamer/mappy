//! Common types and error handling for maplet operations

use thiserror::Error;

/// Error types for maplet operations
#[derive(Error, Debug)]
pub enum MapletError {
    #[error("Maplet is at capacity")]
    CapacityExceeded,

    #[error("Invalid false-positive rate: {0} (must be between 0 and 1)")]
    InvalidErrorRate(f64),

    #[error("Invalid capacity: {0} (must be > 0)")]
    InvalidCapacity(usize),

    #[error("Hash collision limit exceeded")]
    CollisionLimitExceeded,

    #[error("Merge operation failed: {0}")]
    MergeFailed(String),

    #[error("Resize operation failed: {0}")]
    ResizeFailed(String),

    #[error("Serialization error: {0}")]
    SerializationError(String),

    #[error("Internal error: {0}")]
    Internal(String),
}

/// Result type for maplet operations
pub type MapletResult<T> = std::result::Result<T, MapletError>;

/// Statistics for a maplet
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct MapletStats {
    /// Current capacity of the maplet
    pub capacity: usize,

    /// Current number of items stored
    pub len: usize,

    /// Load factor (len / capacity)
    pub load_factor: f64,

    /// Configured false-positive rate
    pub false_positive_rate: f64,

    /// Estimated memory usage in bytes
    pub memory_usage: usize,

    /// Number of hash collisions encountered
    pub num_collisions: u64,

    /// Number of slots used in the filter
    pub slots_used: usize,

    /// Average chain length for collision resolution
    pub avg_chain_length: f64,
}

impl MapletStats {
    /// Create new statistics
    #[must_use]
    pub fn new(capacity: usize, len: usize, false_positive_rate: f64) -> Self {
        Self {
            capacity,
            len,
            load_factor: if capacity > 0 {
                #[allow(clippy::cast_precision_loss)]
                {
                    len as f64 / capacity as f64
                }
            } else {
                0.0
            },
            false_positive_rate,
            memory_usage: 0,
            num_collisions: 0,
            slots_used: 0,
            avg_chain_length: 0.0,
        }
    }

    /// Update statistics with new values
    pub fn update(
        &mut self,
        len: usize,
        memory_usage: usize,
        num_collisions: u64,
        slots_used: usize,
    ) {
        self.len = len;
        self.load_factor = if self.capacity > 0 {
            #[allow(clippy::cast_precision_loss)]
            {
                len as f64 / self.capacity as f64
            }
        } else {
            0.0
        };
        self.memory_usage = memory_usage;
        self.num_collisions = num_collisions;
        self.slots_used = slots_used;
        self.avg_chain_length = if slots_used > 0 {
            #[allow(clippy::cast_precision_loss)]
            {
                num_collisions as f64 / slots_used as f64
            }
        } else {
            0.0
        };
    }
}

/// Configuration for maplet creation
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct MapletConfig {
    /// Initial capacity
    pub capacity: usize,

    /// Target false-positive rate
    pub false_positive_rate: f64,

    /// Maximum load factor before resizing
    pub max_load_factor: f64,

    /// Enable automatic resizing
    pub auto_resize: bool,

    /// Enable deletion support
    pub enable_deletion: bool,

    /// Enable merging support
    pub enable_merging: bool,
}

impl Default for MapletConfig {
    fn default() -> Self {
        Self {
            capacity: 1000,
            false_positive_rate: 0.01,
            max_load_factor: 0.95,
            auto_resize: true,
            enable_deletion: true,
            enable_merging: true,
        }
    }
}

impl MapletConfig {
    /// Create a new configuration
    #[must_use]
    pub fn new(capacity: usize, false_positive_rate: f64) -> Self {
        Self {
            capacity,
            false_positive_rate,
            ..Default::default()
        }
    }

    /// Validate the configuration
    ///
    /// # Errors
    /// Returns an error if capacity is zero, `false_positive_rate` is invalid, or `max_load_factor` is invalid.
    pub fn validate(&self) -> MapletResult<()> {
        if self.capacity == 0 {
            return Err(MapletError::InvalidCapacity(self.capacity));
        }

        if !self.false_positive_rate.is_finite()
            || self.false_positive_rate <= 0.0
            || self.false_positive_rate >= 1.0
        {
            return Err(MapletError::InvalidErrorRate(self.false_positive_rate));
        }

        if !self.max_load_factor.is_finite()
            || self.max_load_factor <= 0.0
            || self.max_load_factor > 1.0
        {
            return Err(MapletError::InvalidErrorRate(self.max_load_factor));
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_maplet_stats() {
        let stats = MapletStats::new(1000, 500, 0.01);
        assert_eq!(stats.capacity, 1000);
        assert_eq!(stats.len, 500);
        assert_eq!(stats.load_factor, 0.5);
        assert_eq!(stats.false_positive_rate, 0.01);
    }

    #[test]
    fn test_maplet_stats_zero_capacity() {
        let stats = MapletStats::new(0, 0, 0.01);
        assert_eq!(stats.capacity, 0);
        assert_eq!(stats.load_factor, 0.0);
    }

    #[test]
    fn test_maplet_stats_update() {
        let mut stats = MapletStats::new(1000, 500, 0.01);
        stats.update(600, 10000, 50, 400);
        assert_eq!(stats.len, 600);
        assert_eq!(stats.memory_usage, 10000);
        assert_eq!(stats.num_collisions, 50);
        assert_eq!(stats.slots_used, 400);
        assert!((stats.load_factor - 0.6).abs() < 0.01);
        assert!((stats.avg_chain_length - 0.125).abs() < 0.01);
    }

    #[test]
    fn test_maplet_stats_update_zero_slots() {
        let mut stats = MapletStats::new(1000, 500, 0.01);
        stats.update(600, 10000, 50, 0);
        assert_eq!(stats.avg_chain_length, 0.0);
    }

    #[test]
    fn test_maplet_config_validation() {
        let config = MapletConfig::new(1000, 0.01);
        assert!(config.validate().is_ok());

        let invalid_capacity = MapletConfig::new(0, 0.01);
        assert!(invalid_capacity.validate().is_err());

        let invalid_error_rate = MapletConfig::new(1000, 1.5);
        assert!(invalid_error_rate.validate().is_err());
    }

    #[test]
    fn test_maplet_config_validation_negative_rate() {
        let config = MapletConfig::new(1000, -0.5);
        assert!(config.validate().is_err());
    }

    #[test]
    fn test_maplet_config_validation_zero_rate() {
        let config = MapletConfig::new(1000, 0.0);
        assert!(config.validate().is_err());
    }

    #[test]
    fn test_maplet_config_validation_invalid_max_load() {
        let mut config = MapletConfig::new(1000, 0.01);
        config.max_load_factor = 1.5;
        assert!(config.validate().is_err());
    }

    #[test]
    fn test_maplet_config_validation_zero_max_load() {
        let mut config = MapletConfig::new(1000, 0.01);
        config.max_load_factor = 0.0;
        assert!(config.validate().is_err());
    }

    #[test]
    fn test_maplet_config_default() {
        let config = MapletConfig::default();
        assert_eq!(config.capacity, 1000);
        assert_eq!(config.false_positive_rate, 0.01);
        assert_eq!(config.max_load_factor, 0.95);
        assert!(config.auto_resize);
        assert!(config.enable_deletion);
        assert!(config.enable_merging);
    }

    #[test]
    fn test_maplet_config_new() {
        let config = MapletConfig::new(500, 0.05);
        assert_eq!(config.capacity, 500);
        assert_eq!(config.false_positive_rate, 0.05);
        assert_eq!(config.max_load_factor, 0.95);
        assert!(config.auto_resize);
    }

    #[test]
    fn test_maplet_error_display() {
        let err = MapletError::CapacityExceeded;
        assert_eq!(format!("{err}"), "Maplet is at capacity");

        let err = MapletError::InvalidErrorRate(0.5);
        assert_eq!(
            format!("{err}"),
            "Invalid false-positive rate: 0.5 (must be between 0 and 1)"
        );

        let err = MapletError::InvalidCapacity(100);
        assert_eq!(format!("{err}"), "Invalid capacity: 100 (must be > 0)");
    }

    #[test]
    fn test_maplet_stats_serialization() {
        let stats = MapletStats::new(1000, 500, 0.01);
        let serialized = serde_json::to_string(&stats).expect("Failed to serialize");
        let deserialized: MapletStats =
            serde_json::from_str(&serialized).expect("Failed to deserialize");
        assert_eq!(deserialized.capacity, 1000);
        assert_eq!(deserialized.len, 500);
    }

    #[test]
    fn test_maplet_config_serialization() {
        let config = MapletConfig::new(1000, 0.01);
        let serialized = serde_json::to_string(&config).expect("Failed to serialize");
        let deserialized: MapletConfig =
            serde_json::from_str(&serialized).expect("Failed to deserialize");
        assert_eq!(deserialized.capacity, 1000);
        assert_eq!(deserialized.false_positive_rate, 0.01);
    }

    #[test]
    fn test_maplet_config_clone() {
        let config = MapletConfig::new(1000, 0.01);
        let cloned = config.clone();
        assert_eq!(cloned.capacity, config.capacity);
        assert_eq!(cloned.false_positive_rate, config.false_positive_rate);
    }

    #[test]
    fn test_maplet_stats_clone() {
        let stats = MapletStats::new(1000, 500, 0.01);
        let cloned = stats.clone();
        assert_eq!(cloned.capacity, stats.capacity);
        assert_eq!(cloned.len, stats.len);
    }
}
