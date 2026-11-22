use crate::{native, WGPUSurfaceImpl};
use ash::{ext, khr, vk};
use parking_lot::Mutex;
use std::{
    fs::File,
    mem::ManuallyDrop,
    os::{fd::FromRawFd, unix::fs::MetadataExt},
    sync::Arc,
};

#[repr(C)]
pub struct WGPUNukDrmSurfaceDescriptor {
    pub fd: i32,
    pub connector_id: u32,
    pub width: u32,
    pub height: u32,
    pub refresh_rate_mhz: u32,
}

#[repr(C)]
#[derive(Default)]
pub struct WGPUNukDrmSurfaceInfo {
    pub width: u32,
    pub height: u32,
    pub refresh_rate_mhz: u32,
    pub plane_index: u32,
}

#[no_mangle]
pub unsafe extern "C" fn wgpuNukInstanceCreateSurfaceDrm(
    instance: native::WGPUInstance,
    descriptor: Option<&WGPUNukDrmSurfaceDescriptor>,
    out_info: Option<&mut WGPUNukDrmSurfaceInfo>,
) -> native::WGPUSurface {
    match create_drm_surface(instance, descriptor, out_info) {
        Ok(surface) => surface,
        Err(msg) => {
            log::error!("wgpuNukInstanceCreateSurfaceDrm: {msg}");
            std::ptr::null()
        }
    }
}

unsafe fn create_drm_surface(
    instance: native::WGPUInstance,
    descriptor: Option<&WGPUNukDrmSurfaceDescriptor>,
    out_info: Option<&mut WGPUNukDrmSurfaceInfo>,
) -> Result<native::WGPUSurface, String> {
    let instance = instance.as_ref().ok_or("invalid instance")?;
    let desc = descriptor.ok_or("invalid descriptor")?;
    let context = &instance.context;

    let hal_instance = context
        .instance
        .as_hal::<hal::api::Vulkan>()
        .ok_or("instance has no Vulkan backend")?;
    let shared = hal_instance.shared_instance();
    if !shared
        .extensions()
        .contains(&ext::acquire_drm_display::NAME)
    {
        return Err("Vulkan driver does not support VK_EXT_acquire_drm_display".into());
    }
    let entry = shared.entry();
    let raw = shared.raw_instance();

    let phys = find_physical_device(raw, desc.fd)?;

    let drm_ext = ext::acquire_drm_display::Instance::new(entry, raw);
    let display = drm_ext
        .get_drm_display(phys, desc.fd, desc.connector_id)
        .map_err(|e| format!("vkGetDrmDisplayEXT(connector {}): {e}", desc.connector_id))?;

    let display_ext = khr::display::Instance::new(entry, raw);
    let modes = display_ext
        .get_display_mode_properties(phys, display)
        .map_err(|e| format!("vkGetDisplayModePropertiesKHR: {e}"))?;
    let native = display_ext
        .get_physical_device_display_properties(phys)
        .ok()
        .and_then(|props| props.into_iter().find(|p| p.display == display))
        .map(|p| (p.physical_resolution.width, p.physical_resolution.height))
        .filter(|&(w, h)| w != 0 && h != 0);
    let mode = pick_mode(&modes, desc.width, desc.height, desc.refresh_rate_mhz, native)
        .ok_or("display has no modes")?;
    let params = mode.parameters;

    let plane = find_plane(&display_ext, phys, display)?;

    log::info!(
        "drm surface: connector {} mode {}x{}@{}mHz plane {plane}",
        desc.connector_id,
        params.visible_region.width,
        params.visible_region.height,
        params.refresh_rate,
    );

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        context.instance_create_surface_from_drm(
            desc.fd,
            plane,
            desc.connector_id,
            params.visible_region.width,
            params.visible_region.height,
            params.refresh_rate,
            None,
        )
    }));
    let surface_id = match result {
        Ok(Ok(id)) => id,
        Ok(Err(e)) => return Err(format!("create_surface_from_drm: {e}")),
        Err(_) => return Err("create_surface_from_drm panicked (is the fd DRM master?)".into()),
    };

    if let Some(out) = out_info {
        *out = WGPUNukDrmSurfaceInfo {
            width: params.visible_region.width,
            height: params.visible_region.height,
            refresh_rate_mhz: params.refresh_rate,
            plane_index: plane,
        };
    }

    Ok(Arc::into_raw(Arc::new(WGPUSurfaceImpl {
        context: context.clone(),
        id: surface_id,
        data: Mutex::new(None),
        has_surface_presented: Arc::default(),
    })))
}

unsafe fn find_physical_device(raw: &ash::Instance, fd: i32) -> Result<vk::PhysicalDevice, String> {
    let file = ManuallyDrop::new(File::from_raw_fd(fd));
    let rdev = file
        .metadata()
        .map_err(|e| format!("fstat on drm fd {fd}: {e}"))?
        .rdev();

    let devices = raw
        .enumerate_physical_devices()
        .map_err(|e| format!("vkEnumeratePhysicalDevices: {e}"))?;
    for device in devices {
        let mut drm_props = vk::PhysicalDeviceDrmPropertiesEXT::default();
        let mut props2 = vk::PhysicalDeviceProperties2::default().push_next(&mut drm_props);
        raw.get_physical_device_properties2(device, &mut props2);

        let primary = makedev(drm_props.primary_major, drm_props.primary_minor);
        let render = makedev(drm_props.render_major, drm_props.render_minor);
        if primary == rdev || render == rdev {
            return Ok(device);
        }
    }
    Err("no Vulkan physical device matches the drm fd".into())
}

fn makedev(major: i64, minor: i64) -> u64 {
    let (major, minor) = (major as u64, minor as u64);
    ((major & 0xffff_f000) << 32)
        | ((major & 0x0000_0fff) << 8)
        | ((minor & 0xffff_ff00) << 12)
        | (minor & 0x0000_00ff)
}

fn pick_mode(
    modes: &[vk::DisplayModePropertiesKHR],
    width: u32,
    height: u32,
    refresh_mhz: u32,
    native: Option<(u32, u32)>,
) -> Option<vk::DisplayModePropertiesKHR> {
    let area = |m: &vk::DisplayModePropertiesKHR| {
        m.parameters.visible_region.width as u64 * m.parameters.visible_region.height as u64
    };

    let with_size = |w: u32, h: u32| -> Vec<_> {
        modes
            .iter()
            .filter(|m| {
                m.parameters.visible_region.width == w && m.parameters.visible_region.height == h
            })
            .copied()
            .collect()
    };

    let requested = if width != 0 && height != 0 { with_size(width, height) } else { Vec::new() };
    let native_modes = native.map(|(w, h)| with_size(w, h)).unwrap_or_default();
    let candidates: Vec<_> = if !requested.is_empty() {
        requested
    } else if !native_modes.is_empty() {
        native_modes
    } else {
        let max_area = modes.iter().map(area).max()?;
        modes
            .iter()
            .filter(|m| area(m) == max_area)
            .copied()
            .collect()
    };

    if refresh_mhz == 0 {
        candidates
            .into_iter()
            .max_by_key(|m| m.parameters.refresh_rate)
    } else {
        candidates
            .into_iter()
            .min_by_key(|m| m.parameters.refresh_rate.abs_diff(refresh_mhz))
    }
}

unsafe fn find_plane(
    display_ext: &khr::display::Instance,
    phys: vk::PhysicalDevice,
    display: vk::DisplayKHR,
) -> Result<u32, String> {
    let planes = display_ext
        .get_physical_device_display_plane_properties(phys)
        .map_err(|e| format!("vkGetPhysicalDeviceDisplayPlanePropertiesKHR: {e}"))?;

    let mut fallback = None;
    for (index, props) in planes.iter().enumerate() {
        let index = index as u32;
        let supported = display_ext
            .get_display_plane_supported_displays(phys, index)
            .unwrap_or_default();
        if !supported.contains(&display) {
            continue;
        }

        if props.current_display == display || props.current_display == vk::DisplayKHR::null() {
            return Ok(index);
        }
        fallback.get_or_insert(index);
    }
    fallback.ok_or_else(|| "no display plane supports this display".into())
}
