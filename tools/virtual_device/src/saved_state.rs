//! A device's durable state as portable bytes — the NVS a physical device carries in a
//! drawer. What travels: the hardware (eFuse keys and factory data), the announced firmware
//! digest, and the flash content — which holds the header the device id derives from, so a
//! restore is the same device.
//! Deliberately NOT here: chain
//! position, power state, RAM — none of that survives a real device leaving the bench
//! (see the fsim-app-restart plan's durable/volatile split).

use crate::factory::SimHardware;
use crate::flash::RamFlash;
use frostsnap_comms::Sha256Digest;

/// One byte of format versioning so a stored saved-state that outlives a layout change
/// fails loudly instead of booting garbage.
const VERSION: u8 = 2;

/// The durable half of one virtual device. Obtain via
/// [`ChainRouter::save_device_state`](crate::ChainRouter::save_device_state); restore via
/// [`ChainRouter::add_device_from_saved_state`](crate::ChainRouter::add_device_from_saved_state).
#[derive(Debug)]
pub struct DeviceSavedState {
    pub hardware: SimHardware,
    pub digest: Sha256Digest,
    pub flash: RamFlash,
}

impl DeviceSavedState {
    pub fn to_bytes(&self) -> Vec<u8> {
        let flash = self.flash.as_bytes();
        let mut bytes = vec![VERSION];
        self.hardware.encode(&mut bytes);
        bytes.extend_from_slice(&self.digest.0);
        bytes.extend_from_slice(flash);
        bytes
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        let (&version, rest) = bytes
            .split_first()
            .ok_or_else(|| "empty device saved-state".to_string())?;
        if version != VERSION {
            return Err(format!(
                "unsupported device saved-state version {version} (expected {VERSION})"
            ));
        }
        let truncated = || format!("device saved-state truncated at {} bytes", bytes.len());
        let (hardware, rest) = SimHardware::decode(rest)?;
        let (digest, flash) = rest.split_at_checked(32).ok_or_else(truncated)?;
        Ok(Self {
            hardware,
            digest: Sha256Digest(digest.try_into().expect("split at 32")),
            flash: RamFlash::from_bytes(flash)?,
        })
    }
}

/// Versions the fleet framing separately from the device layout inside it.
const FLEET_VERSION: u8 = 1;

/// A whole fleet leaving one bench for another: every device's durable state, and the chain
/// they were plugged into. Obtain via
/// [`ChainRouter::pocket_fleet`](crate::ChainRouter::pocket_fleet); restore via
/// [`ChainRouter::restore_fleet`](crate::ChainRouter::restore_fleet).
#[derive(Debug)]
pub struct FleetSavedState {
    /// Each device under the label its owner knew it by; labels are unique.
    pub devices: Vec<(u32, DeviceSavedState)>,
    /// The labels of the chained devices, head first. A device not listed was unplugged.
    pub chain: Vec<u32>,
}

impl FleetSavedState {
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = vec![FLEET_VERSION];
        bytes.extend_from_slice(&(self.devices.len() as u32).to_le_bytes());
        for (label, device) in &self.devices {
            let device = device.to_bytes();
            bytes.extend_from_slice(&label.to_le_bytes());
            bytes.extend_from_slice(&(device.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&device);
        }
        bytes.extend_from_slice(&(self.chain.len() as u32).to_le_bytes());
        for label in &self.chain {
            bytes.extend_from_slice(&label.to_le_bytes());
        }
        bytes
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        let (&version, rest) = bytes
            .split_first()
            .ok_or_else(|| "empty fleet saved-state".to_string())?;
        if version != FLEET_VERSION {
            return Err(format!(
                "unsupported fleet saved-state version {version} (expected {FLEET_VERSION})"
            ));
        }
        let mut reader = Reader {
            rest,
            total: bytes.len(),
        };

        let mut devices: Vec<(u32, DeviceSavedState)> = Vec::new();
        for _ in 0..reader.word()? {
            let label = reader.word()?;
            if devices.iter().any(|(taken, _)| *taken == label) {
                return Err(format!("fleet saved-state lists device {label} twice"));
            }
            let len = reader.word()? as usize;
            devices.push((label, DeviceSavedState::from_bytes(reader.take(len)?)?));
        }
        let mut chain = Vec::new();
        for _ in 0..reader.word()? {
            let label = reader.word()?;
            if !devices.iter().any(|(known, _)| *known == label) {
                return Err(format!(
                    "fleet saved-state chains device {label}, which it does not carry"
                ));
            }
            if chain.contains(&label) {
                return Err(format!("fleet saved-state chains device {label} twice"));
            }
            chain.push(label);
        }
        Ok(Self { devices, chain })
    }
}

struct Reader<'a> {
    rest: &'a [u8],
    total: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], String> {
        let (taken, left) = self
            .rest
            .split_at_checked(len)
            .ok_or_else(|| format!("fleet saved-state truncated at {} bytes", self.total))?;
        self.rest = left;
        Ok(taken)
    }

    fn word(&mut self) -> Result<u32, String> {
        self.take(4)
            .map(|word| u32::from_le_bytes(word.try_into().expect("took 4")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use embedded_storage::nor_flash::NorFlash;

    #[test]
    fn a_fleet_round_trips_and_rejects_what_it_cannot_carry() {
        let device = |seed| DeviceSavedState {
            hardware: SimHardware::provision(seed, 0, crate::SimFactory::Blank),
            digest: Sha256Digest([seed as u8; 32]),
            flash: RamFlash::new(),
        };
        let fleet = FleetSavedState {
            devices: vec![(3, device(1)), (7, device(2))],
            chain: vec![7],
        };
        let bytes = fleet.to_bytes();
        let decoded = FleetSavedState::from_bytes(&bytes).unwrap();
        let labels: Vec<u32> = decoded.devices.iter().map(|(label, _)| *label).collect();
        assert_eq!(labels, vec![3, 7]);
        assert_eq!(decoded.devices[1].1.digest, Sha256Digest([2; 32]));
        assert_eq!(decoded.chain, vec![7]);

        let empty = FleetSavedState {
            devices: vec![],
            chain: vec![],
        };
        let decoded = FleetSavedState::from_bytes(&empty.to_bytes()).unwrap();
        assert!(decoded.devices.is_empty() && decoded.chain.is_empty());

        let stranger = FleetSavedState {
            devices: vec![(3, device(1))],
            chain: vec![4],
        };
        assert!(FleetSavedState::from_bytes(&stranger.to_bytes())
            .unwrap_err()
            .contains("does not carry"));
        let twice = FleetSavedState {
            devices: vec![(3, device(1)), (3, device(2))],
            chain: vec![],
        };
        assert!(FleetSavedState::from_bytes(&twice.to_bytes())
            .unwrap_err()
            .contains("twice"));
        assert!(FleetSavedState::from_bytes(&bytes[..bytes.len() - 2]).is_err());
        assert!(FleetSavedState::from_bytes(&[9])
            .unwrap_err()
            .contains("version"));
    }

    #[test]
    fn round_trips_and_rejects_malformed() {
        let mut flash = RamFlash::new();
        flash.erase(0, 4096).unwrap();
        flash.write(0, &[1, 2, 3, 4]).unwrap();
        let saved = DeviceSavedState {
            hardware: SimHardware::provision(42, 0, crate::SimFactory::Genuine),
            digest: Sha256Digest([7; 32]),
            flash,
        };
        let decoded = DeviceSavedState::from_bytes(&saved.to_bytes()).unwrap();
        assert_eq!(decoded.hardware.seed(), 42);
        assert!(decoded.hardware.same_ds_key(&saved.hardware));
        assert_eq!(decoded.hardware.certificate(), saved.hardware.certificate());
        assert_eq!(decoded.digest, Sha256Digest([7; 32]));
        assert_eq!(decoded.flash.as_bytes(), saved.flash.as_bytes());

        assert!(DeviceSavedState::from_bytes(&[]).is_err());
        assert!(
            DeviceSavedState::from_bytes(&[9])
                .unwrap_err()
                .contains("version"),
            "unknown version fails loudly"
        );
        let mut truncated = saved.to_bytes();
        truncated.truncate(100);
        assert!(DeviceSavedState::from_bytes(&truncated).is_err());
    }

    #[test]
    fn every_factory_survives_a_round_trip() {
        for factory in [crate::SimFactory::Untrusted, crate::SimFactory::Blank] {
            let saved = DeviceSavedState {
                hardware: SimHardware::provision(43, 0, factory),
                digest: Sha256Digest([7; 32]),
                flash: RamFlash::new(),
            };
            let decoded = DeviceSavedState::from_bytes(&saved.to_bytes()).unwrap();
            assert_eq!(
                decoded.hardware.certificate(),
                saved.hardware.certificate(),
                "{factory:?}"
            );
            assert_eq!(
                decoded.hardware.same_ds_key(&saved.hardware),
                factory != crate::SimFactory::Blank,
                "{factory:?}"
            );
        }
    }
}
