use std::ffi::c_char;
use std::fmt::Debug;
use std::sync::Mutex;

use display_types::cea861::dmt_to_mode;
use drm_sys::{
    DRM_MODE_CONNECTOR_Unknown, DRM_MODE_DPMS_OFF, DRM_MODE_DPMS_ON, DRM_MODE_DPMS_STANDBY,
    DRM_MODE_DPMS_SUSPEND, DRM_MODE_TYPE_PREFERRED, drm_mode_modeinfo,
};
use log::Level;
use piaf::{ExtensionLibrary, ScreenSize, VideoMode, capabilities_from_edid, parse_edid};
use syscall::Result;

use crate::GraphicsAdapter;
use crate::kms::objects::{KmsObjectId, KmsObjects};
use crate::kms::properties::{
    CRTC_ID, DPMS, EDID, KmsBlob, KmsPropertyData, TILE, define_object_props,
};
use crate::kms::rc_object::KmsRcObjectRef;

impl<T: GraphicsAdapter> KmsObjects<T> {
    pub fn add_connector(
        &mut self,
        driver_data: T::Connector,
        driver_data_state: <T::Connector as KmsConnectorDriver>::State,
        crtcs: &[KmsObjectId],
    ) -> KmsObjectId {
        let mut possible_crtcs = 0;
        for &crtc in crtcs {
            possible_crtcs = 1 << self.get_crtc(crtc).unwrap().crtc_index;
        }

        let encoder_id = self.add(KmsEncoder {
            crtc_id: KmsObjectId::INVALID,
            possible_crtcs: possible_crtcs,
            possible_clones: 1 << self.encoders.len(),
        });
        self.encoders.push(encoder_id);

        let connector_index = self.connectors.len();
        let connector_id = self.add(Mutex::new(KmsConnector {
            connector_index,
            encoder_id,
            modes: vec![],
            connector_type: DRM_MODE_CONNECTOR_Unknown,
            connector_type_id: self.connectors.len() as u32, // FIXME maybe pick unique id within connector type?
            connection: KmsConnectorStatus::Unknown,
            mm_width: 0,
            mm_height: 0,
            subpixel: DrmSubpixelOrder::Unknown,
            properties: KmsConnector::base_properties(),
            edid: None,
            state: KmsConnectorState {
                dpms: KmsDpms::On,
                crtc_id: KmsObjectId::INVALID,
                driver_data: driver_data_state,
            },
            driver_data,
        }));
        self.connectors.push(connector_id);

        connector_id
    }

    pub fn connector_ids(&self) -> &[KmsObjectId] {
        &self.connectors
    }

    pub fn connectors(&self) -> impl Iterator<Item = &Mutex<KmsConnector<T>>> + use<'_, T> {
        self.connectors
            .iter()
            .map(|&id| self.get_connector(id).unwrap())
    }

    pub fn get_connector(&self, id: KmsObjectId) -> Result<&Mutex<KmsConnector<T>>> {
        self.get(id)
    }

    pub fn set_connector_edid(&mut self, id: KmsObjectId, edid: Vec<u8>) {
        let mut connector = self.get_connector(id).unwrap().lock().unwrap();
        connector.update_from_edid(&edid);

        let old_edid = &connector.edid;
        if let Some(old_edid) = old_edid {
            if old_edid.data() == edid {
                return; // EDID is unchanged; nothing to do
            }
        }
        drop(connector);

        let blob = self.add_blob(edid);
        self.get_connector(id).unwrap().lock().unwrap().edid = Some(blob);
    }

    pub fn encoder_ids(&self) -> &[KmsObjectId] {
        &self.encoders
    }

    pub fn get_encoder(&self, id: KmsObjectId) -> Result<&KmsEncoder> {
        self.get(id)
    }
}

pub trait KmsConnectorDriver: Debug {
    type State: Clone + Debug;
}

impl KmsConnectorDriver for () {
    type State = ();
}

#[derive(Debug)]
pub struct KmsConnector<T: GraphicsAdapter> {
    pub connector_index: usize,
    pub encoder_id: KmsObjectId,
    pub modes: Vec<drm_mode_modeinfo>,
    pub connector_type: u32,
    pub connector_type_id: u32,
    pub connection: KmsConnectorStatus,
    pub mm_width: u32,
    pub mm_height: u32,
    pub subpixel: DrmSubpixelOrder,
    pub properties: Vec<KmsPropertyData<Self>>,
    pub edid: Option<KmsRcObjectRef<KmsBlob>>,
    pub state: KmsConnectorState<T>,
    pub driver_data: T::Connector,
}

#[derive(Debug)]
pub struct KmsConnectorState<T: GraphicsAdapter> {
    pub dpms: KmsDpms,
    pub crtc_id: KmsObjectId,
    pub driver_data: <T::Connector as KmsConnectorDriver>::State,
}

impl<T: GraphicsAdapter> Clone for KmsConnectorState<T> {
    fn clone(&self) -> Self {
        Self {
            dpms: self.dpms.clone(),
            crtc_id: self.crtc_id.clone(),
            driver_data: self.driver_data.clone(),
        }
    }
}

define_object_props!(object, KmsConnector<T: GraphicsAdapter> {
    EDID {
        get => u64::from(object.edid.as_ref().map_or(0, |blob| blob.id().0)),
    }
    DPMS {
        get => object.state.dpms as u64,
    }
    TILE {
        get => {
            // FIXME set this property once we support DP MST
            let _ = object;
            0
        },
    }
    CRTC_ID {
        get => u64::from(object.state.crtc_id.0),
    }
});

impl<T: GraphicsAdapter> KmsConnector<T> {
    pub fn update_from_size(&mut self, width: u32, height: u32) {
        self.modes = vec![modeinfo_for_size(width, height)];
    }

    /// Clear the modes and physical size from the last successful EDID parse.
    pub fn clear_modes(&mut self) {
        self.modes = Vec::new();
        self.mm_height = 0;
        self.mm_width = 0;
    }

    /// No sink, then clear modes and drop the EDID.
    pub fn clear_sink(&mut self) {
        self.clear_modes();
        self.edid = None;
    }

    /// Relatively safe modes for a connected sink that gave no usable mode:
    /// every DMT mode <= 1024x768@61, none preferred
    pub fn fallback_modes() -> Vec<drm_mode_modeinfo> {
        /// Highest ID in the display-types DMT table (4096×2160@59.94)
        const DMT_LAST_ID: u16 = 0x58;
        const MAX_WIDTH: u16 = 1024;
        const MAX_HEIGHT: u16 = 768;
        const MAX_REFRESH_HZ: u32 = 61;

        (1..=DMT_LAST_ID)
            .filter_map(dmt_to_mode)
            .filter_map(|mode| modeinfo_for_detailed_timing(&mode).ok())
            .filter(|info| {
                info.hdisplay <= MAX_WIDTH
                    && info.vdisplay <= MAX_HEIGHT
                    && info.vrefresh <= MAX_REFRESH_HZ
            })
            .collect()
    }

    fn update_from_edid(&mut self, edid: &[u8]) {
        self.clear_modes();

        let library = ExtensionLibrary::with_standard_handlers();
        let parsed = match parse_edid(edid, &library) {
            Ok(parsed) => parsed,
            Err(err) => {
                log::error!("Failed to parse EDID: {err}");
                self.modes = Self::fallback_modes();
                return;
            }
        };
        let caps = capabilities_from_edid(&parsed, &library);

        if let Some(ScreenSize::Physical {
            width_cm,
            height_cm,
        }) = caps.screen_size
        {
            self.mm_width = u32::from(width_cm) * 10;
            self.mm_height = u32::from(height_cm) * 10;
        } else if let Some((width_mm, height_mm)) = caps.preferred_image_size_mm {
            self.mm_width = u32::from(width_mm);
            self.mm_height = u32::from(height_mm);
        } else {
            self.mm_width = 0;
            self.mm_height = 0;
        }

        self.modes = caps
            .supported_modes
            .iter()
            .filter_map(|mode| {
                let is_preferred_mode = caps.preferred_timing.as_ref() == Some(mode);
                match modeinfo_for_detailed_timing(mode) {
                    Ok(mut mode_info) => {
                        if is_preferred_mode {
                            mode_info.type_ |= DRM_MODE_TYPE_PREFERRED;
                        }
                        Some(mode_info)
                    }
                    Err(reason) => {
                        let log_level = if is_preferred_mode {
                            Level::Warn
                        } else {
                            reason.log_level()
                        };
                        log::log!(
                            log_level,
                            "{reason}: {}x{}@{}{} - {:?}",
                            mode.width,
                            mode.height,
                            match mode.refresh_rate {
                                Some(rate) => rate.to_string(),
                                None => String::from("unknown rate"),
                            },
                            if is_preferred_mode { "+" } else { "" },
                            mode.source
                        );

                        None
                    }
                }
            })
            .collect::<Vec<_>>();
        if self.modes.is_empty() {
            log::warn!("No usable mode in EDID, falling back to DMT modes <= 1024x768@61");
            self.modes = Self::fallback_modes();
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum ModeInfoRejectReason {
    /// Not supported yet
    Interlaced,
    /// standard or established timings DMT doesn't list
    NoTiming,
    /// value doesn't fit DRM's modeinfo
    Overflow(&'static str),
    /// nonsense timing (a total of zero: no active area and no blanking)
    ZeroTotal,
}

impl ModeInfoRejectReason {
    fn log_level(&self) -> Level {
        match self {
            Self::Interlaced => Level::Debug,
            Self::NoTiming => Level::Debug,
            Self::Overflow(_) => Level::Warn,
            Self::ZeroTotal => Level::Warn,
        }
    }
}

impl std::fmt::Display for ModeInfoRejectReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Interlaced => f.write_str("Interlaced modes are not supported yet"),
            Self::NoTiming => f.write_str("No timing for this mode (only its size and rate)"),
            Self::Overflow(field) => write!(f, "{field} does not fit DRM's mode fields"),
            Self::ZeroTotal => f.write_str("Zero horizontal or vertical total"),
        }
    }
}

pub fn modeinfo_for_detailed_timing(
    timing: &VideoMode,
) -> Result<drm_mode_modeinfo, ModeInfoRejectReason> {
    if timing.is_interlaced() {
        // interlaced not supported yet;
        // piaf's height is the frame's, the porches are the first field's
        return Err(ModeInfoRejectReason::Interlaced);
    }
    let hdisplay = timing.width;
    let Some(hblank) = timing.h_blank else {
        // piaf gives no timing for timings DMT does not list
        // (some established and standard timings); dropped
        return Err(ModeInfoRejectReason::NoTiming);
    };
    let htotal =
        u16::try_from(u32::from(hdisplay) + 2 * u32::from(timing.h_border) + u32::from(hblank))
            .map_err(|_| ModeInfoRejectReason::Overflow("htotal"))?;
    let hsync_start = u16::try_from(
        u32::from(hdisplay) + u32::from(timing.h_border) + u32::from(timing.h_front_porch),
    )
    .map_err(|_| ModeInfoRejectReason::Overflow("hsync_start"))?;
    let hsync_end = u16::try_from(u32::from(hsync_start) + u32::from(timing.h_sync_width))
        .map_err(|_| ModeInfoRejectReason::Overflow("hsync_end"))?;
    let vdisplay = timing.height;
    let Some(total_lines) = timing.frame_total_lines() else {
        return Err(ModeInfoRejectReason::NoTiming);
    };
    let vtotal =
        u16::try_from(total_lines).map_err(|_| ModeInfoRejectReason::Overflow("vtotal"))?;
    let vsync_start = u16::try_from(
        u32::from(vdisplay) + u32::from(timing.v_border) + u32::from(timing.v_front_porch),
    )
    .map_err(|_| ModeInfoRejectReason::Overflow("vsync_start"))?;
    let vsync_end = u16::try_from(u32::from(vsync_start) + u32::from(timing.v_sync_width))
        .map_err(|_| ModeInfoRejectReason::Overflow("vsync_end"))?;

    let Some(clock) = timing.pixel_clock_khz else {
        // piaf gives no timing for timings DMT does not list
        // (some established and standard timings); dropped
        return Err(ModeInfoRejectReason::NoTiming);
    };
    if vtotal == 0 || htotal == 0 {
        return Err(ModeInfoRejectReason::ZeroTotal);
    }
    let vrefresh = u32::try_from(
        ((u64::from(clock) * 1000) + (u64::from(htotal) * u64::from(vtotal)) / 2)
            / (u64::from(htotal) * u64::from(vtotal)),
    )
    .map_err(|_| ModeInfoRejectReason::Overflow("vrefresh"))?;

    let mut flags = 0;
    match timing.sync {
        Some(piaf::SyncDefinition::DigitalSeparate {
            v_sync_positive,
            h_sync_positive,
        }) => {
            if v_sync_positive {
                flags |= drm_sys::DRM_MODE_FLAG_PVSYNC;
            } else {
                flags |= drm_sys::DRM_MODE_FLAG_NVSYNC;
            }
            if h_sync_positive {
                flags |= drm_sys::DRM_MODE_FLAG_PHSYNC;
            } else {
                flags |= drm_sys::DRM_MODE_FLAG_NHSYNC;
            }
        }
        Some(unsupported) => log::warn!("unsupported sync {:?}", unsupported),
        None => log::warn!("not a DTD mode"),
    }

    let mut modeinfo = drm_mode_modeinfo {
        // The actual visible display size
        hdisplay,
        vdisplay,

        // These are used to calculate the refresh rate
        clock,
        htotal,
        vtotal,
        vscan: 0,
        vrefresh,

        type_: drm_sys::DRM_MODE_TYPE_DRIVER,
        name: [0; 32],

        // These only matter when modesetting physical display adapters. For
        // those we should be able to parse the EDID blob.
        hsync_start,
        hsync_end,
        hskew: 0,
        vsync_start,
        vsync_end,
        flags,
    };

    let name = format!("{hdisplay}x{vdisplay}@{vrefresh}").into_bytes();
    for (to, from) in modeinfo.name.iter_mut().zip(name) {
        *to = from as c_char;
    }

    Ok(modeinfo)
}

pub fn modeinfo_for_size(width: u32, height: u32) -> drm_mode_modeinfo {
    let mut modeinfo = drm_mode_modeinfo {
        // The actual visible display size
        hdisplay: width as u16,
        vdisplay: height as u16,

        // These are used to calculate the refresh rate
        clock: 60 * width * height / 1000,
        htotal: width as u16,
        vtotal: height as u16,
        vscan: 0,
        vrefresh: 60,

        type_: drm_sys::DRM_MODE_TYPE_PREFERRED | drm_sys::DRM_MODE_TYPE_DRIVER,
        name: [0; 32],

        // These only matter when modesetting physical display adapters. For
        // those we should be able to parse the EDID blob.
        hsync_start: width as u16,
        hsync_end: width as u16,
        hskew: 0,
        vsync_start: height as u16,
        vsync_end: height as u16,
        flags: 0,
    };

    let name = format!("{width}x{height}").into_bytes();
    for (to, from) in modeinfo.name.iter_mut().zip(name) {
        *to = from as c_char;
    }

    modeinfo
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[repr(u32)]
pub enum KmsConnectorStatus {
    Disconnected = 0,
    Connected = 1,
    Unknown = 2,
}

#[derive(Debug, Copy, Clone)]
#[repr(u32)]
pub enum DrmSubpixelOrder {
    Unknown = 0,
    HorizontalRGB,
    HorizontalBGR,
    VerticalRGB,
    VerticalBGR,
    None,
}

#[derive(Debug, Copy, Clone)]
#[repr(u64)]
pub enum KmsDpms {
    On = DRM_MODE_DPMS_ON as u64,
    Standby = DRM_MODE_DPMS_STANDBY as u64,
    Suspend = DRM_MODE_DPMS_SUSPEND as u64,
    Off = DRM_MODE_DPMS_OFF as u64,
}

// FIXME can we represent connector and encoder using a single struct?
#[derive(Debug)]
pub struct KmsEncoder {
    pub crtc_id: KmsObjectId,
    pub possible_crtcs: u32,
    pub possible_clones: u32,
}
