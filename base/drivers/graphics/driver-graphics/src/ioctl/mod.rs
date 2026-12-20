use std::collections::HashMap;
use std::sync::Arc;

use redox_ioctl::drm as ipc;
use syscall::{EINVAL, ENOENT, Error};

use crate::kms::objects::{KmsObjectId, KmsObjects};
use crate::{
    Buffer, DrmHandle, GraphicsAdapter, GraphicsResource, MAP_FAKE_OFFSET_MULTIPLIER, VtState,
};

mod crtc;
mod cursor;
mod driver_info;
mod framebuffer;
mod plane;
mod property;

pub(crate) fn call_ioctl<T: GraphicsAdapter>(
    adapter: &mut T,
    objects: &mut KmsObjects<T>,
    active_vt: usize,
    vts: &mut HashMap<usize, VtState<T>>,

    handle: &mut DrmHandle<T>,
    cmd: u64,
    payload: &mut [u8],
) -> syscall::Result<usize> {
    match cmd {
        ipc::VERSION => ipc::DrmVersion::with(payload, |data| driver_info::version(adapter, data)),
        ipc::GET_UNIQUE => {
            ipc::DrmUnique::with(payload, |data| driver_info::get_unique(handle, data))
        }
        ipc::SET_VERSION => ipc::DrmSetVersion::with(payload, |data| {
            driver_info::set_version(adapter, handle, data)
        }),
        ipc::GET_CAP => ipc::DrmGetCap::with(payload, |data| driver_info::get_cap(adapter, data)),
        ipc::SET_CLIENT_CAP => ipc::DrmSetClientCap::with(payload, |data| {
            driver_info::set_client_cap(adapter, handle, data)
        }),
        ipc::MODE_CARD_RES => ipc::DrmModeCardRes::with(payload, |mut data| {
            let conn_ids = objects
                .connector_ids()
                .iter()
                .map(|id| id.0)
                .collect::<Vec<_>>();
            let crtc_ids = objects.crtc_ids().iter().map(|id| id.0).collect::<Vec<_>>();
            let enc_ids = objects
                .encoder_ids()
                .iter()
                .map(|id| id.0)
                .collect::<Vec<_>>();
            let fb_ids = objects.fb_ids().iter().map(|id| id.0).collect::<Vec<_>>();
            data.set_fb_id_ptr(&fb_ids);
            data.set_crtc_id_ptr(&crtc_ids);
            data.set_connector_id_ptr(&conn_ids);
            data.set_encoder_id_ptr(&enc_ids);
            data.set_min_width(adapter.min_max_fb_size().0);
            data.set_max_width(adapter.min_max_fb_size().1);
            data.set_min_height(adapter.min_max_fb_size().2);
            data.set_max_height(adapter.min_max_fb_size().3);
            Ok(0)
        }),
        ipc::MODE_GET_CRTC => ipc::DrmModeCrtc::with(payload, |data| crtc::get_crtc(objects, data)),
        ipc::MODE_SET_CRTC => ipc::DrmModeCrtc::with(payload, |data| {
            crtc::set_crtc(adapter, objects, active_vt, vts, handle, data)
        }),
        ipc::MODE_CURSOR => ipc::DrmModeCursor::with(payload, |data| {
            cursor::mode_cursor(adapter, objects, active_vt, vts, handle, data)
        }),
        ipc::MODE_SETGAMMA => ipc::DrmModeCrtcLut::with(payload, |data| {
            crtc::set_gamma(adapter, objects, vts, handle, data)
        }),
        ipc::MODE_GET_ENCODER => ipc::DrmModeGetEncoder::with(payload, |mut data| {
            let encoder = objects.get_encoder(KmsObjectId(data.encoder_id()))?;
            data.set_crtc_id(encoder.crtc_id.0);
            data.set_possible_crtcs(encoder.possible_crtcs);
            data.set_possible_clones(encoder.possible_clones);
            Ok(0)
        }),
        ipc::MODE_GET_CONNECTOR => ipc::DrmModeGetConnector::with(payload, |mut data| {
            if data.count_modes() == 0 {
                adapter.probe_connector(objects, KmsObjectId(data.connector_id()))?;
            }
            let connector = objects
                .get_connector(KmsObjectId(data.connector_id()))?
                .lock()
                .unwrap();
            data.set_encoders_ptr(&[connector.encoder_id.0]);
            data.set_modes_ptr(&connector.modes);
            data.set_connector_type(data.connector_type());
            data.set_connector_type_id(data.connector_type_id());
            data.set_connection(connector.connection as u32);
            data.set_mm_width(connector.mm_width);
            data.set_mm_height(connector.mm_height);
            data.set_subpixel(connector.subpixel as u32);
            drop(connector);
            let (props, prop_vals) =
                objects.get_object_properties_data(KmsObjectId(data.connector_id()))?;
            data.set_props_ptr(&props);
            data.set_prop_values_ptr(&prop_vals);
            Ok(0)
        }),
        ipc::MODE_GET_PROPERTY => ipc::DrmModeGetProperty::with(payload, |data| {
            property::mode_get_property(objects, data)
        }),
        ipc::MODE_GET_PROP_BLOB => {
            ipc::DrmModeGetBlob::with(payload, |data| property::mode_get_prop_blob(objects, data))
        }
        ipc::MODE_GET_FB => ipc::DrmModeFbCmd::with(payload, |data| {
            framebuffer::mode_get_fb(objects, handle, data)
        }),
        ipc::MODE_ADD_FB => ipc::DrmModeFbCmd::with(payload, |data| {
            framebuffer::mode_add_fb(adapter, objects, handle, data)
        }),
        ipc::MODE_RM_FB => ipc::StandinForUint::with(payload, |data| {
            framebuffer::mode_rm_fb(adapter, objects, active_vt, vts, handle, data)
        }),
        ipc::MODE_DIRTYFB => ipc::DrmModeFbDirtyCmd::with(payload, |data| {
            framebuffer::mode_dirtyfb(adapter, objects, active_vt, handle, data)
        }),
        ipc::MODE_CREATE_DUMB => ipc::DrmModeCreateDumb::with(payload, |mut data| {
            if data.bpp() != 32 || data.flags() != 0 {
                return Err(Error::new(EINVAL));
            }

            let (buffer, pitch) = adapter.create_dumb_buffer(data.width(), data.height());

            data.set_pitch(pitch);
            data.set_size(buffer.size() as u64);

            handle.next_buffer_id += 1;
            handle
                .buffers
                .insert(handle.next_buffer_id, Arc::new(buffer));
            data.set_handle(handle.next_buffer_id);
            Ok(0)
        }),
        ipc::MODE_MAP_DUMB => ipc::DrmModeMapDumb::with(payload, |mut data| {
            if data.offset() != 0 {
                return Err(Error::new(EINVAL));
            }

            let buffer_id = data.handle();

            if !handle.buffers.contains_key(&buffer_id) {
                return Err(Error::new(ENOENT));
            }

            // FIXME use a better scheme for creating map offsets
            assert!(handle.buffers[&buffer_id].size() < MAP_FAKE_OFFSET_MULTIPLIER);

            data.set_offset((buffer_id as usize * MAP_FAKE_OFFSET_MULTIPLIER) as u64);

            Ok(0)
        }),
        ipc::MODE_DESTROY_DUMB => ipc::DrmModeDestroyDumb::with(payload, |data| {
            if handle.buffers.remove(&data.handle()).is_none() {
                return Err(Error::new(ENOENT));
            }
            Ok(0)
        }),
        ipc::MODE_GET_PLANE_RES => ipc::DrmModeGetPlaneRes::with(payload, |data| {
            plane::get_plane_res(adapter, objects, handle, data)
        }),
        ipc::MODE_SET_PLANE => ipc::DrmModeSetPlane::with(payload, |data| {
            plane::set_plane(adapter, objects, active_vt, vts, handle, data)
        }),
        ipc::MODE_GET_PLANE => {
            ipc::DrmModeGetPlane::with(payload, |data| plane::get_plane(objects, data))
        }
        ipc::MODE_ADD_FB2 => ipc::DrmModeFbCmd2::with(payload, |data| {
            framebuffer::mode_add_fb2(adapter, objects, handle, data)
        }),
        ipc::MODE_OBJ_GET_PROPERTIES => ipc::DrmModeObjGetProperties::with(payload, |data| {
            property::mode_obj_get_properties(objects, data)
        }),
        ipc::MODE_CURSOR2 => ipc::DrmModeCursor2::with(payload, |data| {
            cursor::mode_cursor2(adapter, objects, active_vt, vts, handle, data)
        }),
        ipc::MODE_GET_FB2 => ipc::DrmModeFbCmd2::with(payload, |data| {
            framebuffer::mode_get_fb2(objects, handle, data)
        }),
        ipc::MODE_CLOSE_FB => {
            ipc::DrmModeClosefb::with(payload, |data| framebuffer::mode_close_fb(handle, data))
        }
        ipc::SET_CLIENT_NAME => ipc::DrmSetClientName::with(payload, |data| {
            if data.name().len() > ipc::DRM_CLIENT_NAME_MAX_LEN as usize {
                return Err(Error::new(EINVAL));
            }
            handle.client_name = [0; _];
            handle.client_name[..data.name().len()].copy_from_slice(data.name());
            Ok(0)
        }),

        _ => Err(Error::new(EINVAL)),
    }
}

pub(crate) fn call_ioctl_handles<T: GraphicsAdapter>(
    _adapter: &mut T,
    _objects: &mut KmsObjects<T>,
    _active_vt: usize,
    _vts: &mut HashMap<usize, VtState<T>>,

    handle: &mut DrmHandle<T>,
    cmd: u64,
    handles: &mut [GraphicsResource<T>],
    _payload: &mut [u8],
) -> syscall::Result<usize> {
    match cmd {
        ipc::PRIME_FD_TO_HANDLE => {
            let buffer = match handles {
                [GraphicsResource::DrmBuffer(drm_buffer)] => drm_buffer.buffer.clone(),
                _ => return Err(Error::new(EINVAL)),
            };
            // FIXME reuse existing id if the client already has a reference to this buffer
            handle.next_buffer_id += 1;
            handle.buffers.insert(handle.next_buffer_id, buffer);
            Ok(handle.next_buffer_id as usize)
        }

        _ => Err(Error::new(EINVAL)),
    }
}
