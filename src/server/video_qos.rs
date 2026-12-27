use super::*;
use scrap::codec::{Quality, BR_BALANCED, BR_BEST, BR_SPEED};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

/*
SubnetDesk is LAN/VPN-only, so its default video profile starts at 200% custom
quality and 60 FPS without WAN-style delay-based downshifts. Explicit client
quality/FPS choices and decoder capacity feedback are still respected.

The legacy ratio adjustment helpers remain available for encoder compatibility,
but `abr_config` stays disabled in the LAN-only product path.
*/

// Constants
pub const FPS: u32 = 60;
pub const MIN_FPS: u32 = 1;
pub const MAX_FPS: u32 = 120;
pub const INIT_FPS: u32 = FPS;

// Bitrate ratio constants for different quality levels
const BR_MAX: f32 = 40.0; // 2000 * 2 / 100
const BR_MIN: f32 = 0.2;
const BR_MIN_HIGH_RESOLUTION: f32 = 0.1; // For high resolution, BR_MIN is still too high, so we set a lower limit
const MAX_BR_MULTIPLE: f32 = 1.0;
const LAN_DEFAULT_BITRATE_RATIO: f32 = crate::common::LAN_DEFAULT_QUALITY as f32 / 50.0;

const HISTORY_DELAY_LEN: usize = 2;
const ADJUST_RATIO_INTERVAL: usize = 3; // Adjust quality ratio every 3 seconds
const DYNAMIC_SCREEN_THRESHOLD: usize = 2; // Allow increase quality ratio if encode more than 2 times in one second
const DELAY_THRESHOLD_150MS: u32 = 150; // 150ms is the threshold for good network condition

#[derive(Default, Debug, Clone)]
struct UserDelay {
    delay_history: VecDeque<u32>,
    rtt_calculator: RttCalculator,
}

impl UserDelay {
    fn add_delay(&mut self, delay: u32) {
        self.rtt_calculator.update(delay);
        if self.delay_history.len() > HISTORY_DELAY_LEN {
            self.delay_history.pop_front();
        }
        self.delay_history.push_back(delay);
    }

    // Average delay minus RTT
    fn avg_delay(&self) -> u32 {
        let len = self.delay_history.len();
        if len > 0 {
            let avg_delay = self.delay_history.iter().sum::<u32>() / len as u32;

            // If RTT is available, subtract it from average delay to get actual network latency
            if let Some(rtt) = self.rtt_calculator.get_rtt() {
                if avg_delay > rtt {
                    avg_delay - rtt
                } else {
                    avg_delay
                }
            } else {
                avg_delay
            }
        } else {
            DELAY_THRESHOLD_150MS
        }
    }
}

// User session data structure
#[derive(Default, Debug, Clone)]
struct UserData {
    joined_at: Option<Instant>,
    auto_adjust_fps: Option<u32>,
    custom_fps: Option<u32>,
    quality: Option<(i64, Quality)>, // (time, quality)
    delay: UserDelay,
    record: bool,
}

#[derive(Default, Debug, Clone)]
struct DisplayData {
    send_counter: usize, // Number of times encode during period
    support_changing_quality: bool,
}

// Main QoS controller structure
pub struct VideoQoS {
    ratio: f32,
    users: HashMap<i32, UserData>,
    displays: HashMap<String, DisplayData>,
    bitrate_store: u32,
    adjust_ratio_instant: Instant,
    abr_config: bool,
}

impl Default for VideoQoS {
    fn default() -> Self {
        VideoQoS {
            ratio: LAN_DEFAULT_BITRATE_RATIO,
            users: Default::default(),
            displays: Default::default(),
            bitrate_store: 0,
            adjust_ratio_instant: Instant::now(),
            abr_config: false,
        }
    }
}

// Basic functionality
impl VideoQoS {
    /// Return the requested encoder rate and actual capture rate for one stream.
    pub fn frame_rates(&self, subscribers: impl Iterator<Item = i32>) -> (u32, u32) {
        let now = Instant::now();
        subscribers
            .filter_map(|id| self.users.get(&id))
            .map(|user| {
                let requested = user.custom_fps.unwrap_or(FPS);
                let mut effective = requested.min(user.auto_adjust_fps.unwrap_or(MAX_FPS));
                if user
                    .joined_at
                    .is_some_and(|joined| now - joined < Duration::from_secs(1))
                {
                    effective = effective.min(INIT_FPS);
                }
                (requested, effective)
            })
            .reduce(|(a_requested, a_effective), (b_requested, b_effective)| {
                (a_requested.min(b_requested), a_effective.min(b_effective))
            })
            .unwrap_or((FPS, FPS))
    }

    // Store bitrate for later use
    pub fn store_bitrate(&mut self, bitrate: u32) {
        self.bitrate_store = bitrate;
    }

    // Get stored bitrate
    pub fn bitrate(&self) -> u32 {
        self.bitrate_store
    }

    // Get current bitrate ratio with bounds checking
    pub fn ratio(&mut self) -> f32 {
        if self.ratio < BR_MIN_HIGH_RESOLUTION || self.ratio > BR_MAX {
            self.ratio = BR_BALANCED;
        }
        self.ratio
    }

    // Check if any user is in recording mode
    pub fn record(&self) -> bool {
        self.users.iter().any(|u| u.1.record)
    }

    pub fn set_support_changing_quality(&mut self, video_service_name: &str, support: bool) {
        if let Some(display) = self.displays.get_mut(video_service_name) {
            display.support_changing_quality = support;
        }
    }

    // Check if variable bitrate encoding is supported and enabled
    pub fn in_vbr_state(&self) -> bool {
        self.abr_config && self.displays.iter().all(|e| e.1.support_changing_quality)
    }
}

// User session management
impl VideoQoS {
    // Initialize new user session
    pub fn on_connection_open(&mut self, id: i32) {
        self.users.insert(
            id,
            UserData {
                joined_at: Some(Instant::now()),
                ..Default::default()
            },
        );
        // SubnetDesk only accepts LAN/VPN direct connections. Do not apply the
        // WAN-oriented bitrate ramp and delay-based quality reduction by default.
        self.abr_config = false;
    }

    // Clean up user session
    pub fn on_connection_close(&mut self, id: i32) {
        self.users.remove(&id);
        if self.users.is_empty() {
            *self = Default::default();
        }
    }

    pub fn user_custom_fps(&mut self, id: i32, fps: u32) {
        if fps < MIN_FPS || fps > MAX_FPS {
            return;
        }
        if let Some(user) = self.users.get_mut(&id) {
            if user.custom_fps.replace(fps) != Some(fps) {
                // The client measures decoder capacity again after an explicit rate change.
                user.auto_adjust_fps = None;
            }
        }
    }

    pub fn user_auto_adjust_fps(&mut self, id: i32, fps: u32) {
        if fps < MIN_FPS || fps > MAX_FPS {
            return;
        }
        if let Some(user) = self.users.get_mut(&id) {
            user.auto_adjust_fps = Some(fps);
        }
    }

    pub fn user_image_quality(&mut self, id: i32, image_quality: i32) {
        let convert_quality = |q: i32| -> Quality {
            if q == ImageQuality::Balanced.value() {
                Quality::Balanced
            } else if q == ImageQuality::Low.value() {
                Quality::Low
            } else if q == ImageQuality::Best.value() {
                Quality::Best
            } else {
                let b = ((q >> 8 & 0xFFF) * 2) as f32 / 100.0;
                Quality::Custom(b.clamp(BR_MIN, BR_MAX))
            }
        };

        let quality = Some((hbb_common::get_time(), convert_quality(image_quality)));
        if let Some(user) = self.users.get_mut(&id) {
            user.quality = quality;
            // update ratio directly
            self.ratio = self.latest_quality().ratio();
        }
    }

    pub fn user_record(&mut self, id: i32, v: bool) {
        if let Some(user) = self.users.get_mut(&id) {
            user.record = v;
        }
    }

    pub fn user_network_delay(&mut self, id: i32, delay: u32) {
        if let Some(user) = self.users.get_mut(&id) {
            let delay = delay.max(10);
            user.delay.add_delay(delay);
        }
    }

    pub fn user_delay_response_elapsed(&mut self, id: i32, elapsed: u128) {
        if let Some(user) = self.users.get_mut(&id) {
            if elapsed > 2000 {
                user.delay.add_delay(elapsed as u32);
            }
        }
    }
}

// Common adjust functions
impl VideoQoS {
    pub fn new_display(&mut self, video_service_name: String) {
        self.displays
            .insert(video_service_name, DisplayData::default());
    }

    pub fn remove_display(&mut self, video_service_name: &str) {
        self.displays.remove(video_service_name);
    }

    pub fn update_display_data(&mut self, video_service_name: &str, send_counter: usize) {
        if let Some(display) = self.displays.get_mut(video_service_name) {
            display.send_counter += send_counter;
        }
        let abr_enabled = self.in_vbr_state();
        if abr_enabled {
            if self.adjust_ratio_instant.elapsed().as_secs() >= ADJUST_RATIO_INTERVAL as u64 {
                let dynamic_screen = self
                    .displays
                    .iter()
                    .any(|d| d.1.send_counter >= ADJUST_RATIO_INTERVAL * DYNAMIC_SCREEN_THRESHOLD);
                self.displays.iter_mut().for_each(|d| {
                    d.1.send_counter = 0;
                });
                self.adjust_ratio(dynamic_screen);
            }
        } else {
            self.ratio = self.latest_quality().ratio();
        }
    }

    // Get latest quality settings from all users
    pub fn latest_quality(&self) -> Quality {
        self.users
            .iter()
            .map(|(_, u)| u.quality)
            .filter(|q| *q != None)
            .max_by(|a, b| a.unwrap_or_default().0.cmp(&b.unwrap_or_default().0))
            .flatten()
            .unwrap_or((0, Quality::Custom(LAN_DEFAULT_BITRATE_RATIO)))
            .1
    }

    // Adjust quality ratio based on network delay and screen changes
    fn adjust_ratio(&mut self, dynamic_screen: bool) {
        if !self.in_vbr_state() {
            return;
        }
        // Get maximum delay from all users
        let max_delay = self.users.iter().map(|u| u.1.delay.avg_delay()).max();
        let Some(max_delay) = max_delay else {
            return;
        };

        let target_quality = self.latest_quality();
        let target_ratio = self.latest_quality().ratio();
        let current_ratio = self.ratio;
        let current_bitrate = self.bitrate();

        // Calculate minimum ratio for high resolution (1Mbps baseline)
        let ratio_1mbps = if current_bitrate > 0 {
            Some((current_ratio * 1000.0 / current_bitrate as f32).max(BR_MIN_HIGH_RESOLUTION))
        } else {
            None
        };

        // Calculate ratio for adding 150kbps bandwidth
        let ratio_add_150kbps = if current_bitrate > 0 {
            Some((current_bitrate + 150) as f32 * current_ratio / current_bitrate as f32)
        } else {
            None
        };

        // Set minimum ratio based on quality mode
        let min = match target_quality {
            Quality::Best => {
                // For Best quality, ensure minimum 1Mbps for high resolution
                let mut min = BR_BEST / 2.5;
                if let Some(ratio_1mbps) = ratio_1mbps {
                    if min > ratio_1mbps {
                        min = ratio_1mbps;
                    }
                }
                min.max(BR_MIN)
            }
            Quality::Balanced => {
                let mut min = (BR_BALANCED / 2.0).min(0.4);
                if let Some(ratio_1mbps) = ratio_1mbps {
                    if min > ratio_1mbps {
                        min = ratio_1mbps;
                    }
                }
                min.max(BR_MIN_HIGH_RESOLUTION)
            }
            Quality::Low => BR_MIN_HIGH_RESOLUTION,
            Quality::Custom(_) => BR_MIN_HIGH_RESOLUTION,
        };
        let max = target_ratio * MAX_BR_MULTIPLE;

        let mut v = current_ratio;

        // Adjust ratio based on network delay thresholds
        if max_delay < 50 {
            if dynamic_screen {
                v = current_ratio * 1.15;
            }
        } else if max_delay < 100 {
            if dynamic_screen {
                v = current_ratio * 1.1;
            }
        } else if max_delay < DELAY_THRESHOLD_150MS {
            if dynamic_screen {
                v = current_ratio * 1.05;
            }
        } else if max_delay < 200 {
            v = current_ratio * 0.95;
        } else if max_delay < 300 {
            v = current_ratio * 0.9;
        } else if max_delay < 500 {
            v = current_ratio * 0.85;
        } else {
            v = current_ratio * 0.8;
        }

        // Limit quality increase rate for better stability
        if let Some(ratio_add_150kbps) = ratio_add_150kbps {
            if v > ratio_add_150kbps
                && ratio_add_150kbps > current_ratio
                && current_ratio >= BR_SPEED
            {
                v = ratio_add_150kbps;
            }
        }

        self.ratio = v.clamp(min, max);
        self.adjust_ratio_instant = Instant::now();
    }

    // Apply current client limits without waiting for a network-delay sample.
}

#[derive(Default, Debug, Clone)]
struct RttCalculator {
    min_rtt: Option<u32>,        // Historical minimum RTT ever observed
    window_min_rtt: Option<u32>, // Minimum RTT within last 60 samples
    smoothed_rtt: Option<u32>,   // Smoothed RTT estimation
    samples: VecDeque<u32>,      // Last 60 RTT samples
}

impl RttCalculator {
    const WINDOW_SAMPLES: usize = 60; // Keep last 60 samples
    const MIN_SAMPLES: usize = 10; // Require at least 10 samples
    const ALPHA: f32 = 0.5; // Smoothing factor for weighted average

    /// Update RTT estimates with a new sample
    pub fn update(&mut self, delay: u32) {
        // 1. Update historical minimum RTT
        match self.min_rtt {
            Some(min_rtt) if delay < min_rtt => self.min_rtt = Some(delay),
            None => self.min_rtt = Some(delay),
            _ => {}
        }

        // 2. Update sample window
        if self.samples.len() >= Self::WINDOW_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back(delay);

        // 3. Calculate minimum RTT within the window
        self.window_min_rtt = self.samples.iter().min().copied();

        // 4. Calculate smoothed RTT
        // Use weighted average if we have enough samples
        if self.samples.len() >= Self::WINDOW_SAMPLES {
            if let (Some(min), Some(window_min)) = (self.min_rtt, self.window_min_rtt) {
                // Weighted average of historical minimum and window minimum
                let new_srtt =
                    ((1.0 - Self::ALPHA) * min as f32 + Self::ALPHA * window_min as f32) as u32;
                self.smoothed_rtt = Some(new_srtt);
            }
        }
    }

    /// Get current RTT estimate
    /// Returns None if no valid estimation is available
    pub fn get_rtt(&self) -> Option<u32> {
        if let Some(rtt) = self.smoothed_rtt {
            return Some(rtt);
        }
        if self.samples.len() >= Self::MIN_SAMPLES {
            if let Some(rtt) = self.min_rtt {
                return Some(rtt);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lan_profile_starts_at_200_percent_and_sixty_fps() {
        let qos = VideoQoS::default();

        assert_eq!(qos.frame_rates([].into_iter()), (60, 60));
        assert_eq!(qos.latest_quality().ratio(), 4.0);
    }

    #[test]
    fn explicit_bitrate_overrides_the_lan_default() {
        let mut qos = VideoQoS::default();
        qos.on_connection_open(1);
        qos.user_image_quality(1, 100 << 8);
        assert_eq!(qos.latest_quality().ratio(), 2.0);
        qos.user_image_quality(1, 250 << 8);
        assert_eq!(qos.latest_quality().ratio(), 5.0);
    }

    #[test]
    fn lan_network_delay_does_not_throttle_the_frame_budget() {
        let mut qos = VideoQoS::default();
        qos.on_connection_open(1);

        qos.user_network_delay(1, 750);

        assert_eq!(qos.frame_rates([1].into_iter()), (60, 60));
    }

    #[test]
    fn explicit_client_frame_cap_is_still_respected() {
        let mut qos = VideoQoS::default();
        qos.on_connection_open(1);
        qos.user_custom_fps(1, 30);

        qos.user_network_delay(1, 10);

        assert_eq!(qos.frame_rates([1].into_iter()), (30, 30));
    }

    #[test]
    fn higher_target_uses_client_capacity_after_startup_without_a_delay_sample() {
        let mut qos = VideoQoS::default();
        qos.on_connection_open(1);
        qos.user_custom_fps(1, 120);
        assert_eq!(qos.frame_rates([1].into_iter()), (120, 60));

        qos.users.get_mut(&1).unwrap().joined_at = Some(Instant::now() - Duration::from_secs(1));
        assert_eq!(qos.frame_rates([1].into_iter()), (120, 120));

        qos.user_auto_adjust_fps(1, 85);
        assert_eq!(qos.frame_rates([1].into_iter()), (120, 85));
        qos.user_custom_fps(1, 60);
        qos.user_auto_adjust_fps(1, 120);
        assert_eq!(qos.frame_rates([1].into_iter()), (60, 60));
    }

    #[test]
    fn an_explicit_rate_change_discards_the_previous_decoder_limit() {
        let mut qos = VideoQoS::default();
        qos.on_connection_open(1);
        qos.users.get_mut(&1).unwrap().joined_at = Some(Instant::now() - Duration::from_secs(1));
        qos.user_custom_fps(1, 60);
        qos.user_auto_adjust_fps(1, 50);

        qos.user_custom_fps(1, 60);
        assert_eq!(qos.frame_rates([1].into_iter()), (60, 50));
        qos.user_custom_fps(1, 120);
        assert_eq!(qos.frame_rates([1].into_iter()), (120, 120));
        qos.user_auto_adjust_fps(1, 95);
        assert_eq!(qos.frame_rates([1].into_iter()), (120, 95));
    }

    #[test]
    fn a_new_viewer_limits_only_the_streams_they_watch() {
        let mut qos = VideoQoS::default();
        qos.on_connection_open(1);
        qos.user_custom_fps(1, 120);
        qos.users.get_mut(&1).unwrap().joined_at = Some(Instant::now() - Duration::from_secs(1));
        qos.on_connection_open(2);
        qos.user_custom_fps(2, 120);

        assert_eq!(qos.frame_rates([1].into_iter()), (120, 120));
        assert_eq!(qos.frame_rates([1, 2].into_iter()), (120, 60));
        assert_eq!(qos.frame_rates([2].into_iter()), (120, 60));
    }
}
