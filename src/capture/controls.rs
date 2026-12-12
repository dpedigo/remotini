//! Camera controls: the V4L2 controls PipeWire's V4L2 source exposes as node properties, read from
//! its `PropInfo` and `Props` pods, and the `Props` pod that changes them. Nothing here talks to
//! PipeWire.
//!
//! The V4L2 source keys a few controls by name (`SPA_PROP_brightness`, ...) and every other one by
//! `SPA_PROP_START_CUSTOM` plus its V4L2 control id. Values are the control's own, in its own units.

use std::collections::HashMap;

use pipewire::spa::param::ParamType;
use pipewire::spa::pod::{ChoiceValue, Object, Property, Value};
use pipewire::spa::sys;
use pipewire::spa::utils::{ChoiceEnum, SpaTypes};

use super::format::{decode_pod, property_raw, serialize};

/// A camera control that can be read and changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Control {
    Brightness,
    /// Whether brightness is set automatically.
    BrightnessAuto,
    Contrast,
    Hue,
    HueAuto,
    /// Kelvin.
    WhiteBalanceTemperature,
    WhiteBalanceAuto,
    BacklightCompensation,
    /// Exposure time in units of 100 µs.
    Exposure,
    /// A menu: 0 auto, 1 manual, 2 shutter priority, 3 aperture priority (`V4L2_EXPOSURE_*`).
    ExposureAuto,
    /// Arc seconds.
    Pan,
    /// Arc seconds.
    Tilt,
    Focus,
    FocusAuto,
    Zoom,
}

impl Control {
    const ALL: [Self; 15] = [
        Self::Brightness,
        Self::BrightnessAuto,
        Self::Contrast,
        Self::Hue,
        Self::HueAuto,
        Self::WhiteBalanceTemperature,
        Self::WhiteBalanceAuto,
        Self::BacklightCompensation,
        Self::Exposure,
        Self::ExposureAuto,
        Self::Pan,
        Self::Tilt,
        Self::Focus,
        Self::FocusAuto,
        Self::Zoom,
    ];

    /// The node property that holds the control: a named one, or the custom one for its
    /// `V4L2_CID_*`.
    fn key(self) -> u32 {
        let cid = match self {
            Self::Brightness => return sys::SPA_PROP_brightness,
            Self::Contrast => return sys::SPA_PROP_contrast,
            Self::Hue => return sys::SPA_PROP_hue,
            Self::Exposure => return sys::SPA_PROP_exposure,
            Self::BrightnessAuto => 0x0098_0920,
            Self::HueAuto => 0x0098_0919,
            Self::WhiteBalanceTemperature => 0x0098_091a,
            Self::WhiteBalanceAuto => 0x0098_090c,
            Self::BacklightCompensation => 0x0098_091c,
            Self::ExposureAuto => 0x009a_0901,
            Self::Pan => 0x009a_0908,
            Self::Tilt => 0x009a_0909,
            Self::Focus => 0x009a_090a,
            Self::FocusAuto => 0x009a_090c,
            Self::Zoom => 0x009a_090d,
        };
        sys::SPA_PROP_START_CUSTOM + cid
    }

    fn from_key(key: u32) -> Option<Self> {
        Self::ALL.into_iter().find(|control| control.key() == key)
    }
}

/// The values a control takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Allowed {
    /// From `min` to `max` in steps of `step`.
    Range { min: i32, max: i32, step: i32 },
    /// 0 or 1.
    Switch,
    /// One of these.
    Menu(Vec<i32>),
}

/// One control of a camera.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlInfo {
    pub allowed: Allowed,
    pub default: i32,
    /// The value when the controls were read.
    pub value: i32,
}

/// `V4L2_EXPOSURE_MANUAL`; the other entries of the exposure menu are automatic.
const EXPOSURE_MANUAL: i32 = 1;
/// Automatic exposure entries, preferred first: aperture priority (what UVC cameras call auto),
/// then fully automatic.
const EXPOSURE_AUTO: [i32; 2] = [3, 0];

impl ControlInfo {
    /// For a control that switches an automatic mode (a switch, or the exposure menu): the value
    /// that turns the mode on, or off, if the control has one.
    pub fn auto_value(&self, on: bool) -> Option<i32> {
        match &self.allowed {
            Allowed::Switch => Some(i32::from(on)),
            Allowed::Menu(entries) if on => EXPOSURE_AUTO
                .into_iter()
                .find(|entry| entries.contains(entry)),
            Allowed::Menu(entries) => entries
                .contains(&EXPOSURE_MANUAL)
                .then_some(EXPOSURE_MANUAL),
            Allowed::Range { .. } => None,
        }
    }

    /// For a control that switches an automatic mode: whether the mode is on.
    pub fn is_auto(&self) -> bool {
        match &self.allowed {
            Allowed::Menu(_) => self.value != EXPOSURE_MANUAL,
            _ => self.value != 0,
        }
    }
}

/// The controls of a camera.
pub type Controls = HashMap<Control, ControlInfo>;

/// The control a decoded `PropInfo` pod describes, with its values and default. `None` for other
/// controls and for types other than integer ranges, switches and menus.
fn info_from_value(value: &Value) -> Option<(Control, Allowed, i32)> {
    let Value::Object(object) = value else {
        return None;
    };
    let property = |key| property_raw(object, key);
    let Some(Value::Id(id)) = property(sys::SPA_PROP_INFO_id) else {
        return None;
    };
    let control = Control::from_key(id.0)?;
    // A menu's type is its default; its entries are the numbers among the labels (number, name,
    // number, ...).
    let menu = |default: i32| {
        let Some(Value::Struct(labels)) = property(sys::SPA_PROP_INFO_labels) else {
            return None;
        };
        let entries: Vec<i32> = labels
            .iter()
            .filter_map(|label| match label {
                Value::Int(number) => Some(*number),
                _ => None,
            })
            .collect();
        (!entries.is_empty()).then_some((Allowed::Menu(entries), default))
    };
    let (allowed, default) = match property(sys::SPA_PROP_INFO_type)? {
        Value::Int(default) => menu(*default)?,
        Value::Choice(ChoiceValue::Int(choice)) => match &choice.1 {
            ChoiceEnum::Step {
                default,
                min,
                max,
                step,
            } if min <= max => (
                Allowed::Range {
                    min: *min,
                    max: *max,
                    step: (*step).max(1),
                },
                *default,
            ),
            ChoiceEnum::Range { default, min, max } if min <= max => (
                Allowed::Range {
                    min: *min,
                    max: *max,
                    step: 1,
                },
                *default,
            ),
            ChoiceEnum::None(default) | ChoiceEnum::Enum { default, .. } => menu(*default)?,
            _ => return None,
        },
        Value::Choice(ChoiceValue::Bool(choice)) => {
            let default = match &choice.1 {
                ChoiceEnum::None(default) | ChoiceEnum::Enum { default, .. } => *default,
                _ => return None,
            };
            (Allowed::Switch, i32::from(default))
        }
        _ => return None,
    };
    Some((control, allowed, default))
}

/// The control values in a decoded `Props` pod.
fn values_from_value(value: &Value) -> Vec<(Control, i32)> {
    let Value::Object(object) = value else {
        return Vec::new();
    };
    object
        .properties
        .iter()
        .filter_map(|property| {
            let control = Control::from_key(property.key)?;
            let value = match property.value {
                Value::Int(value) => value,
                Value::Bool(value) => i32::from(value),
                _ => return None,
            };
            Some((control, value))
        })
        .collect()
}

/// Collects a camera's `PropInfo` and `Props` pods into its controls.
#[derive(Default)]
pub(super) struct ControlsReader {
    infos: Vec<(Control, Allowed, i32)>,
    values: HashMap<Control, i32>,
}

impl ControlsReader {
    pub(super) fn add(&mut self, param: ParamType, bytes: &[u8]) {
        let Some(value) = decode_pod(bytes) else {
            return;
        };
        if param == ParamType::PropInfo {
            self.infos.extend(info_from_value(&value));
        } else if param == ParamType::Props {
            self.values.extend(values_from_value(&value));
        }
    }

    /// The controls that were described. One without a value has its default.
    pub(super) fn finish(self) -> Controls {
        self.infos
            .into_iter()
            .map(|(control, allowed, default)| {
                let value = self.values.get(&control).copied().unwrap_or(default);
                (
                    control,
                    ControlInfo {
                        allowed,
                        default,
                        value,
                    },
                )
            })
            .collect()
    }
}

/// The `Props` pod that sets `changes`, in order.
pub(super) fn set_controls_pod(changes: &[(Control, i32)]) -> anyhow::Result<Vec<u8>> {
    let object = Object {
        type_: SpaTypes::ObjectParamProps.as_raw(),
        id: ParamType::Props.as_raw(),
        properties: changes
            .iter()
            .map(|(control, value)| Property::new(control.key(), Value::Int(*value)))
            .collect(),
    };
    serialize(object)
}

#[cfg(test)]
mod tests {
    use pipewire::spa::utils::{Choice, ChoiceFlags, Id};

    use super::*;

    fn info(key: u32, kind: Value, labels: Option<Vec<Value>>) -> Vec<u8> {
        let mut properties = vec![
            Property::new(sys::SPA_PROP_INFO_id, Value::Id(Id(key))),
            Property::new(sys::SPA_PROP_INFO_type, kind),
            Property::new(
                sys::SPA_PROP_INFO_description,
                Value::String("a control".into()),
            ),
        ];
        if let Some(labels) = labels {
            properties.push(Property::new(
                sys::SPA_PROP_INFO_labels,
                Value::Struct(labels),
            ));
        }
        pod(
            sys::SPA_TYPE_OBJECT_PropInfo,
            ParamType::PropInfo,
            properties,
        )
    }

    fn pod(type_: u32, id: ParamType, properties: Vec<Property>) -> Vec<u8> {
        serialize(Object {
            type_,
            id: id.as_raw(),
            properties,
        })
        .unwrap()
    }

    fn step(default: i32, min: i32, max: i32, step: i32) -> Value {
        Value::Choice(ChoiceValue::Int(Choice(
            ChoiceFlags::empty(),
            ChoiceEnum::Step {
                default,
                min,
                max,
                step,
            },
        )))
    }

    fn custom(cid: u32) -> u32 {
        sys::SPA_PROP_START_CUSTOM + cid
    }

    /// What PipeWire 1.6's V4L2 source reports for a Logitech C920, trimmed.
    fn c920() -> Controls {
        let mut reader = ControlsReader::default();
        reader.add(
            ParamType::PropInfo,
            &info(sys::SPA_PROP_brightness, step(128, 0, 255, 1), None),
        );
        reader.add(
            ParamType::PropInfo,
            &info(
                custom(0x0098_090c),
                Value::Choice(ChoiceValue::Bool(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Enum {
                        default: true,
                        alternatives: vec![true, false],
                    },
                ))),
                None,
            ),
        );
        reader.add(
            ParamType::PropInfo,
            &info(
                custom(0x009a_0901),
                Value::Int(3),
                Some(vec![
                    Value::Int(1),
                    Value::String("Manual Mode".into()),
                    Value::Int(3),
                    Value::String("Aperture Priority Mode".into()),
                ]),
            ),
        );
        // Saturation: not a control Remotini uses.
        reader.add(
            ParamType::PropInfo,
            &info(sys::SPA_PROP_saturation, step(128, 0, 255, 1), None),
        );
        reader.add(
            ParamType::Props,
            &pod(
                sys::SPA_TYPE_OBJECT_Props,
                ParamType::Props,
                vec![
                    Property::new(sys::SPA_PROP_device, Value::String("/dev/video0".into())),
                    Property::new(sys::SPA_PROP_brightness, Value::Int(140)),
                    Property::new(custom(0x0098_090c), Value::Bool(false)),
                ],
            ),
        );
        reader.finish()
    }

    #[test]
    fn reads_ranges_switches_and_menus() {
        let controls = c920();
        assert_eq!(controls.len(), 3);
        assert_eq!(
            controls[&Control::Brightness],
            ControlInfo {
                allowed: Allowed::Range {
                    min: 0,
                    max: 255,
                    step: 1
                },
                default: 128,
                value: 140,
            }
        );
        assert_eq!(
            controls[&Control::WhiteBalanceAuto],
            ControlInfo {
                allowed: Allowed::Switch,
                default: 1,
                value: 0,
            }
        );
        // No value in Props: the default.
        assert_eq!(
            controls[&Control::ExposureAuto],
            ControlInfo {
                allowed: Allowed::Menu(vec![1, 3]),
                default: 3,
                value: 3,
            }
        );
    }

    #[test]
    fn keys_round_trip() {
        for control in Control::ALL {
            assert_eq!(Control::from_key(control.key()), Some(control));
        }
        assert_eq!(Control::from_key(sys::SPA_PROP_device), None);
        assert_eq!(Control::from_key(custom(0x0098_0902)), None);
    }

    #[test]
    fn set_pod_keeps_the_order() {
        let bytes =
            set_controls_pod(&[(Control::ExposureAuto, 1), (Control::Exposure, 312)]).unwrap();
        let Some(Value::Object(object)) = decode_pod(&bytes) else {
            panic!("not an object");
        };
        assert_eq!(object.type_, sys::SPA_TYPE_OBJECT_Props);
        assert_eq!(object.id, ParamType::Props.as_raw());
        let keys: Vec<(u32, Value)> = object
            .properties
            .into_iter()
            .map(|property| (property.key, property.value))
            .collect();
        assert_eq!(
            keys,
            [
                (custom(0x009a_0901), Value::Int(1)),
                (sys::SPA_PROP_exposure, Value::Int(312)),
            ]
        );
    }
}
