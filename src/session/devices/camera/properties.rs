//! Camera properties (MS-RDPECAM version 2): which local controls stand for which property, and
//! the conversion between them.
//!
//! Windows treats the properties as `IAMCameraControl` and `IAMVideoProcAmp` settings, in their
//! units: exposure in log2 seconds, pan and tilt in degrees. The other properties keep the
//! camera's own values, as Windows' own UVC driver does. A property with an automatic mode is
//! backed by two controls, its value and its switch (or menu, for exposure).

use ironrdp_rdpecam::ErrorCode;
use ironrdp_rdpecam::pdu::{
    PropertyDescription, PropertyId, PropertyMode, PropertySet, PropertyValue,
};

use crate::capture::{Allowed, Control, ControlInfo, Controls};

/// How a property's values relate to its control's.
#[derive(Clone, Copy)]
enum Unit {
    Same,
    /// Degrees for arc seconds.
    Degrees,
    /// log2 seconds for units of 100 µs.
    Log2Seconds,
}

struct Binding {
    set: PropertySet,
    id: PropertyId,
    value: Control,
    auto: Option<Control>,
    unit: Unit,
}

const fn bind(
    set: PropertySet,
    id: PropertyId,
    value: Control,
    auto: Option<Control>,
    unit: Unit,
) -> Binding {
    Binding {
        set,
        id,
        value,
        auto,
        unit,
    }
}

const CAMERA: PropertySet = PropertySet::CAMERA_CONTROL;
const AMP: PropertySet = PropertySet::VIDEO_PROC_AMP;

#[rustfmt::skip]
const BINDINGS: [Binding; 10] = [
    bind(CAMERA, PropertyId::CAMERA_CONTROL_EXPOSURE, Control::Exposure, Some(Control::ExposureAuto), Unit::Log2Seconds),
    bind(CAMERA, PropertyId::CAMERA_CONTROL_FOCUS, Control::Focus, Some(Control::FocusAuto), Unit::Same),
    bind(CAMERA, PropertyId::CAMERA_CONTROL_PAN, Control::Pan, None, Unit::Degrees),
    bind(CAMERA, PropertyId::CAMERA_CONTROL_TILT, Control::Tilt, None, Unit::Degrees),
    bind(CAMERA, PropertyId::CAMERA_CONTROL_ZOOM, Control::Zoom, None, Unit::Same),
    bind(AMP, PropertyId::VIDEO_PROC_AMP_BACKLIGHT_COMPENSATION, Control::BacklightCompensation, None, Unit::Same),
    bind(AMP, PropertyId::VIDEO_PROC_AMP_BRIGHTNESS, Control::Brightness, Some(Control::BrightnessAuto), Unit::Same),
    bind(AMP, PropertyId::VIDEO_PROC_AMP_CONTRAST, Control::Contrast, None, Unit::Same),
    bind(AMP, PropertyId::VIDEO_PROC_AMP_HUE, Control::Hue, Some(Control::HueAuto), Unit::Same),
    bind(AMP, PropertyId::VIDEO_PROC_AMP_WHITE_BALANCE, Control::WhiteBalanceTemperature, Some(Control::WhiteBalanceAuto), Unit::Same),
];

/// The capabilities of a property with an automatic mode.
const MANUAL_AND_AUTO: PropertyMode = PropertyMode(PropertyMode::MANUAL.0 | PropertyMode::AUTO.0);

impl Unit {
    /// A control value as a property value.
    fn to_property(self, value: i32) -> i32 {
        match self {
            Self::Same => value,
            Self::Degrees => (f64::from(value) / 3600.0).round() as i32,
            Self::Log2Seconds => (f64::from(value.max(1)) / 10_000.0).log2().round() as i32,
        }
    }

    /// A property value as a control value.
    fn to_control(self, value: i32) -> i64 {
        match self {
            Self::Same => i64::from(value),
            Self::Degrees => i64::from(value) * 3600,
            Self::Log2Seconds => (10_000.0 * f64::from(value).exp2()).round() as i64,
        }
    }

    /// The property range within a control range: whole property values only.
    fn range(self, min: i32, max: i32, step: i32) -> (i32, i32, i32) {
        match self {
            Self::Same => (min, max, step),
            Self::Degrees => (
                (f64::from(min) / 3600.0).ceil() as i32,
                (f64::from(max) / 3600.0).floor() as i32,
                (step / 3600).max(1),
            ),
            Self::Log2Seconds => {
                let log2 = |value: i32| (f64::from(value.max(1)) / 10_000.0).log2();
                (log2(min).ceil() as i32, log2(max).floor() as i32, 1)
            }
        }
    }
}

/// The nearest value `allowed` takes to `wanted`.
fn snap(wanted: i64, min: i32, max: i32, step: i32) -> i32 {
    let (min64, max64, step64) = (i64::from(min), i64::from(max), i64::from(step.max(1)));
    let steps = (wanted.clamp(min64, max64) - min64 + step64 / 2) / step64;
    let value = (min64 + steps * step64).min(max64);
    i32::try_from(value).unwrap_or(max)
}

/// A camera's controls seen as MS-RDPECAM properties.
#[derive(Debug, Default)]
pub(super) struct Properties {
    controls: Controls,
    /// Counts the changes, so a read that started before one doesn't undo it.
    changes: u64,
}

impl Properties {
    #[cfg(test)]
    fn new(controls: Controls) -> Self {
        Self {
            controls,
            ..Self::default()
        }
    }

    /// The number of changes so far: what to give [`Self::update`] with a read started now.
    pub(super) fn changes(&self) -> u64 {
        self.changes
    }

    /// Takes `controls`, read from the camera after the first `changes` changes were sent, unless
    /// another change was made since: the read doesn't show it, and the next one will.
    pub(super) fn update(&mut self, controls: Controls, changes: u64) {
        if changes == self.changes {
            self.controls = controls;
        }
    }

    /// The property `set`/`id`, if the camera has it.
    fn find(&self, set: PropertySet, id: PropertyId) -> Result<Described<'_>, ErrorCode> {
        BINDINGS
            .iter()
            .find(|binding| binding.set == set && binding.id == id)
            .and_then(|binding| self.describe(binding))
            .ok_or(if set.is_known() {
                ErrorCode::ItemNotFound
            } else {
                ErrorCode::SetNotFound
            })
    }

    /// The property `binding` names, if the camera has its value control.
    fn describe(&self, binding: &'static Binding) -> Option<Described<'_>> {
        let value = self.controls.get(&binding.value)?;
        let Allowed::Range { min, max, step } = value.allowed else {
            return None;
        };
        let control_range = (min, max, step);
        let (min, max, step) = binding.unit.range(min, max, step);
        if min > max {
            return None;
        }
        // An automatic mode that can't be turned off would ignore the values Windows sets.
        let auto = match binding
            .auto
            .and_then(|control| Some((control, self.controls.get(&control)?)))
        {
            None => None,
            Some((control, info)) => Some(Auto {
                control,
                info,
                on: info.auto_value(true)?,
                off: info.auto_value(false)?,
            }),
        };
        Some(Described {
            binding,
            value,
            control_range,
            min,
            max,
            step,
            auto,
        })
    }

    /// Every property the camera has.
    pub(super) fn descriptions(&self) -> Vec<PropertyDescription> {
        BINDINGS
            .iter()
            .filter_map(|binding| self.describe(binding))
            .map(|found| PropertyDescription {
                property_set: found.binding.set,
                property_id: found.binding.id,
                capabilities: if found.auto.is_some() {
                    MANUAL_AND_AUTO
                } else {
                    PropertyMode::MANUAL
                },
                min_value: found.min,
                max_value: found.max,
                step: found.step,
                default_value: found.property_value(found.value.default),
            })
            .collect()
    }

    /// The value and mode of a property.
    pub(super) fn value(
        &self,
        set: PropertySet,
        id: PropertyId,
    ) -> Result<PropertyValue, ErrorCode> {
        let found = self.find(set, id)?;
        Ok(PropertyValue {
            mode: if found.auto.as_ref().is_some_and(|auto| auto.info.is_auto()) {
                PropertyMode::AUTO
            } else {
                PropertyMode::MANUAL
            },
            value: found.property_value(found.value.value),
        })
    }

    /// The control changes that give a property `wanted`, in the order to make them. `wanted` is
    /// within the property's description. Nothing is recorded until [`Self::record`].
    pub(super) fn change(
        &self,
        set: PropertySet,
        id: PropertyId,
        wanted: PropertyValue,
    ) -> Result<Vec<(Control, i32)>, ErrorCode> {
        let found = self.find(set, id)?;
        let auto_on = wanted.mode == PropertyMode::AUTO;
        let mut changes = Vec::new();
        if let Some(auto) = &found.auto {
            changes.push((auto.control, if auto_on { auto.on } else { auto.off }));
        } else if auto_on {
            return Err(ErrorCode::OperationNotSupported);
        }
        // An automatic mode keeps the value the camera chose.
        if !auto_on {
            let (min, max, step) = found.control_range;
            let wanted = found.binding.unit.to_control(wanted.value);
            changes.push((found.binding.value, snap(wanted, min, max, step)));
        }
        Ok(changes)
    }

    /// Records `changes`, sent to the camera, as the controls' values.
    pub(super) fn record(&mut self, changes: &[(Control, i32)]) {
        for (control, value) in changes {
            if let Some(info) = self.controls.get_mut(control) {
                info.value = *value;
            }
        }
        self.changes += 1;
    }
}

/// A property the camera has: its binding, value control, ranges and, if it has one it can switch,
/// automatic control.
struct Described<'a> {
    binding: &'static Binding,
    value: &'a ControlInfo,
    /// The value control's `min`, `max` and `step`.
    control_range: (i32, i32, i32),
    /// The rest are in property units.
    min: i32,
    max: i32,
    step: i32,
    auto: Option<Auto<'a>>,
}

/// The control that switches a property's automatic mode, and its values for on and off.
struct Auto<'a> {
    control: Control,
    info: &'a ControlInfo,
    on: i32,
    off: i32,
}

impl Described<'_> {
    /// A value of the value control in property units, within the property's range.
    fn property_value(&self, control: i32) -> i32 {
        self.binding
            .unit
            .to_property(control)
            .clamp(self.min, self.max)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Plans a change and records it as sent.
    fn apply(
        properties: &mut Properties,
        set: PropertySet,
        id: PropertyId,
        value: PropertyValue,
    ) -> Result<Vec<(Control, i32)>, ErrorCode> {
        let changes = properties.change(set, id, value)?;
        properties.record(&changes);
        Ok(changes)
    }

    fn manual(value: i32) -> PropertyValue {
        PropertyValue {
            mode: PropertyMode::MANUAL,
            value,
        }
    }

    #[test]
    fn a_planned_change_records_nothing() {
        let properties = c920();
        let changes = properties.change(AMP, PropertyId::VIDEO_PROC_AMP_BRIGHTNESS, manual(10));
        assert_eq!(changes, Ok(vec![(Control::Brightness, 10)]));
        assert_eq!(
            properties.value(AMP, PropertyId::VIDEO_PROC_AMP_BRIGHTNESS),
            Ok(manual(140))
        );
        assert_eq!(properties.changes(), 0);
    }

    fn range(min: i32, max: i32, step: i32, default: i32, value: i32) -> ControlInfo {
        ControlInfo {
            allowed: Allowed::Range { min, max, step },
            default,
            value,
        }
    }

    /// A Logitech C920 as PipeWire 1.6 reports it.
    fn c920() -> Properties {
        let switch = |value| ControlInfo {
            allowed: Allowed::Switch,
            default: 1,
            value,
        };
        Properties::new(Controls::from([
            (Control::Brightness, range(0, 255, 1, 128, 140)),
            (Control::Contrast, range(0, 255, 1, 128, 128)),
            (
                Control::WhiteBalanceTemperature,
                range(2000, 6500, 1, 4000, 4000),
            ),
            (Control::WhiteBalanceAuto, switch(1)),
            (Control::BacklightCompensation, range(0, 1, 1, 0, 0)),
            (
                Control::ExposureAuto,
                ControlInfo {
                    allowed: Allowed::Menu(vec![1, 3]),
                    default: 3,
                    value: 3,
                },
            ),
            (Control::Exposure, range(3, 2047, 1, 250, 250)),
            (Control::Pan, range(-36000, 36000, 3600, 0, 7200)),
            (Control::Tilt, range(-36000, 36000, 3600, 0, 0)),
            (Control::Focus, range(0, 250, 5, 0, 0)),
            (Control::FocusAuto, switch(1)),
            (Control::Zoom, range(100, 500, 1, 100, 100)),
        ]))
    }

    fn describe(properties: &Properties, set: PropertySet, id: PropertyId) -> PropertyDescription {
        *properties
            .descriptions()
            .iter()
            .find(|d| d.property_set == set && d.property_id == id)
            .expect("described")
    }

    #[test]
    fn describes_what_the_camera_has() {
        let properties = c920();
        // No hue, no roll; saturation and gain are no properties.
        assert_eq!(properties.descriptions().len(), 9);
        assert_eq!(
            describe(
                &properties,
                PropertySet::VIDEO_PROC_AMP,
                PropertyId::VIDEO_PROC_AMP_BRIGHTNESS
            ),
            PropertyDescription {
                property_set: PropertySet::VIDEO_PROC_AMP,
                property_id: PropertyId::VIDEO_PROC_AMP_BRIGHTNESS,
                capabilities: PropertyMode::MANUAL,
                min_value: 0,
                max_value: 255,
                step: 1,
                default_value: 128,
            }
        );
        let white = describe(
            &properties,
            PropertySet::VIDEO_PROC_AMP,
            PropertyId::VIDEO_PROC_AMP_WHITE_BALANCE,
        );
        assert_eq!(white.capabilities, MANUAL_AND_AUTO);
    }

    #[test]
    fn exposure_is_in_log2_seconds() {
        let properties = c920();
        // 0.3 ms to 204.7 ms: 2^-11 s to 2^-3 s; 25 ms is nearest 2^-5 s.
        let exposure = describe(
            &properties,
            PropertySet::CAMERA_CONTROL,
            PropertyId::CAMERA_CONTROL_EXPOSURE,
        );
        assert_eq!(
            (
                exposure.min_value,
                exposure.max_value,
                exposure.step,
                exposure.default_value
            ),
            (-11, -3, 1, -5)
        );
        assert_eq!(exposure.capabilities, MANUAL_AND_AUTO);
        assert_eq!(
            properties.value(
                PropertySet::CAMERA_CONTROL,
                PropertyId::CAMERA_CONTROL_EXPOSURE
            ),
            Ok(PropertyValue {
                mode: PropertyMode::AUTO,
                value: -5
            })
        );
    }

    #[test]
    fn manual_exposure_turns_auto_off_first() {
        let mut properties = c920();
        let changes = apply(
            &mut properties,
            PropertySet::CAMERA_CONTROL,
            PropertyId::CAMERA_CONTROL_EXPOSURE,
            PropertyValue {
                mode: PropertyMode::MANUAL,
                value: -7,
            },
        );
        // 2^-7 s = 7.8 ms = 78 units of 100 µs.
        assert_eq!(
            changes,
            Ok(vec![(Control::ExposureAuto, 1), (Control::Exposure, 78)])
        );
        assert_eq!(
            properties.value(
                PropertySet::CAMERA_CONTROL,
                PropertyId::CAMERA_CONTROL_EXPOSURE
            ),
            Ok(PropertyValue {
                mode: PropertyMode::MANUAL,
                value: -7
            })
        );
        let changes = apply(
            &mut properties,
            PropertySet::CAMERA_CONTROL,
            PropertyId::CAMERA_CONTROL_EXPOSURE,
            PropertyValue {
                mode: PropertyMode::AUTO,
                value: 0,
            },
        );
        assert_eq!(changes, Ok(vec![(Control::ExposureAuto, 3)]));
    }

    #[test]
    fn pan_is_in_degrees() {
        let mut properties = c920();
        let pan = describe(
            &properties,
            PropertySet::CAMERA_CONTROL,
            PropertyId::CAMERA_CONTROL_PAN,
        );
        assert_eq!((pan.min_value, pan.max_value, pan.step), (-10, 10, 1));
        assert_eq!(pan.capabilities, PropertyMode::MANUAL);
        assert_eq!(
            properties.value(PropertySet::CAMERA_CONTROL, PropertyId::CAMERA_CONTROL_PAN),
            Ok(PropertyValue {
                mode: PropertyMode::MANUAL,
                value: 2
            })
        );
        let changes = apply(
            &mut properties,
            PropertySet::CAMERA_CONTROL,
            PropertyId::CAMERA_CONTROL_PAN,
            PropertyValue {
                mode: PropertyMode::MANUAL,
                value: -3,
            },
        );
        assert_eq!(changes, Ok(vec![(Control::Pan, -10800)]));
        // No automatic pan.
        let auto = apply(
            &mut properties,
            PropertySet::CAMERA_CONTROL,
            PropertyId::CAMERA_CONTROL_PAN,
            PropertyValue {
                mode: PropertyMode::AUTO,
                value: 0,
            },
        );
        assert_eq!(auto, Err(ErrorCode::OperationNotSupported));
    }

    #[test]
    fn values_snap_to_the_step() {
        let mut properties = c920();
        let changes = apply(
            &mut properties,
            PropertySet::CAMERA_CONTROL,
            PropertyId::CAMERA_CONTROL_FOCUS,
            PropertyValue {
                mode: PropertyMode::MANUAL,
                value: 13,
            },
        );
        assert_eq!(
            changes,
            Ok(vec![(Control::FocusAuto, 0), (Control::Focus, 15)])
        );
        assert_eq!(snap(300, 0, 250, 5), 250);
        assert_eq!(snap(-5, 0, 250, 5), 0);
    }

    #[test]
    fn a_read_from_before_a_change_does_not_undo_it() {
        let mut properties = c920();
        let brightness = |properties: &Properties| {
            properties
                .value(
                    PropertySet::VIDEO_PROC_AMP,
                    PropertyId::VIDEO_PROC_AMP_BRIGHTNESS,
                )
                .unwrap()
                .value
        };
        let before = properties.changes();
        let stale = c920().controls;
        apply(
            &mut properties,
            PropertySet::VIDEO_PROC_AMP,
            PropertyId::VIDEO_PROC_AMP_BRIGHTNESS,
            PropertyValue {
                mode: PropertyMode::MANUAL,
                value: 200,
            },
        )
        .unwrap();
        properties.update(stale, before);
        assert_eq!(brightness(&properties), 200);

        let mut fresh = c920().controls;
        fresh.get_mut(&Control::Brightness).unwrap().value = 201;
        properties.update(fresh, properties.changes());
        assert_eq!(brightness(&properties), 201);
    }

    #[test]
    fn exposure_that_cannot_be_manual_is_not_offered() {
        let mut controls = c920().controls;
        controls.get_mut(&Control::ExposureAuto).unwrap().allowed = Allowed::Menu(vec![3]);
        let properties = Properties::new(controls);
        assert_eq!(
            properties.value(
                PropertySet::CAMERA_CONTROL,
                PropertyId::CAMERA_CONTROL_EXPOSURE
            ),
            Err(ErrorCode::ItemNotFound)
        );
    }

    #[test]
    fn missing_properties_and_sets() {
        let properties = c920();
        assert_eq!(
            properties.value(PropertySet::VIDEO_PROC_AMP, PropertyId::VIDEO_PROC_AMP_HUE),
            Err(ErrorCode::ItemNotFound)
        );
        assert_eq!(
            properties.value(PropertySet(9), PropertyId(1)),
            Err(ErrorCode::SetNotFound)
        );
        assert!(Properties::default().descriptions().is_empty());
    }
}
