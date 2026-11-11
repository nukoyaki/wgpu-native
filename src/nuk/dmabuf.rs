use crate::{conv, native, utils::string_view_into_label, TextureData, WGPUTextureImpl};
use ash::vk;
use std::{os::fd::FromRawFd, sync::Arc};

#[repr(C)]
#[derive(Default)]
pub struct WGPUNukDmaBufInfo {
    pub fd: i32,
    pub stride: u32,
    pub offset: u64,
    pub size: u64,
    pub modifier: u64,
}

const DRM_FORMAT_MOD_LINEAR: u64 = 0;

#[no_mangle]
pub unsafe extern "C" fn wgpuNukDeviceCreateDmaBufTexture(
    device: native::WGPUDevice,
    descriptor: Option<&native::WGPUTextureDescriptor>,
    out_info: Option<&mut WGPUNukDmaBufInfo>,
) -> native::WGPUTexture {
    match create_dmabuf_texture(device, descriptor, out_info) {
        Ok(texture) => texture,
        Err(msg) => {
            log::error!("wgpuNukDeviceCreateDmaBufTexture: {msg}");
            std::ptr::null()
        }
    }
}

unsafe fn create_dmabuf_texture(
    device: native::WGPUDevice,
    descriptor: Option<&native::WGPUTextureDescriptor>,
    out_info: Option<&mut WGPUNukDmaBufInfo>,
) -> Result<native::WGPUTexture, String> {
    let device = device.as_ref().ok_or("invalid device")?;
    let descriptor = descriptor.ok_or("invalid descriptor")?;
    let out_info = out_info.ok_or("out_info is NULL")?;
    let context = &device.context;

    let format = conv::map_texture_format(descriptor.format).ok_or("invalid texture format")?;
    let vk_format = match format {
        wgt::TextureFormat::Rgba8Unorm => vk::Format::R8G8B8A8_UNORM,
        wgt::TextureFormat::Rgba8UnormSrgb => vk::Format::R8G8B8A8_SRGB,
        wgt::TextureFormat::Bgra8Unorm => vk::Format::B8G8R8A8_UNORM,
        wgt::TextureFormat::Bgra8UnormSrgb => vk::Format::B8G8R8A8_SRGB,
        other => return Err(format!("unsupported format {other:?}")),
    };

    let dimension =
        conv::map_texture_dimension(descriptor.dimension).unwrap_or(wgt::TextureDimension::D2);
    if dimension != wgt::TextureDimension::D2
        || descriptor.size.depthOrArrayLayers != 1
        || descriptor.mipLevelCount != 1
        || descriptor.sampleCount != 1
        || descriptor.viewFormatCount != 0
    {
        return Err("only 2D, 1 layer, 1 mip, 1 sample, no view formats is supported".into());
    }

    let width = descriptor.size.width;
    let height = descriptor.size.height;
    if width == 0 || height == 0 {
        return Err("zero sized texture".into());
    }

    let usage: wgt::TextureUsages =
        conv::from_u64_bits(descriptor.usage).ok_or("invalid texture usage")?;

    let mut vk_usage = vk::ImageUsageFlags::empty();
    let mut hal_usage = wgt::TextureUses::empty();
    if usage.contains(wgt::TextureUsages::COPY_SRC) {
        vk_usage |= vk::ImageUsageFlags::TRANSFER_SRC;
        hal_usage |= wgt::TextureUses::COPY_SRC;
    }
    if usage.contains(wgt::TextureUsages::COPY_DST) {
        vk_usage |= vk::ImageUsageFlags::TRANSFER_DST;
        hal_usage |= wgt::TextureUses::COPY_DST;
    }
    if usage.contains(wgt::TextureUsages::TEXTURE_BINDING) {
        vk_usage |= vk::ImageUsageFlags::SAMPLED;
        hal_usage |= wgt::TextureUses::RESOURCE;
    }
    if usage.contains(wgt::TextureUsages::STORAGE_BINDING) {
        vk_usage |= vk::ImageUsageFlags::STORAGE;
        hal_usage |= wgt::TextureUses::STORAGE_READ_WRITE;
    }
    if usage.contains(wgt::TextureUsages::RENDER_ATTACHMENT) {
        vk_usage |= vk::ImageUsageFlags::COLOR_ATTACHMENT;
        hal_usage |= wgt::TextureUses::COLOR_TARGET;
    }
    if vk_usage.is_empty() {
        return Err("texture needs at least one usage".into());
    }

    let hal_device = context
        .device_as_hal::<hal::api::Vulkan>(device.id)
        .ok_or("device is not using the Vulkan backend")?;

    let enabled = hal_device.enabled_device_extensions();
    for ext in [
        ash::khr::external_memory_fd::NAME,
        ash::ext::external_memory_dma_buf::NAME,
    ] {
        if !enabled.contains(&ext) {
            return Err(format!("device extension {ext:?} is not enabled"));
        }
    }

    let raw = hal_device.raw_device().clone();
    let instance = hal_device.shared_instance().raw_instance();
    let phys = hal_device.raw_physical_device();

    {
        let mut ext_info = vk::PhysicalDeviceExternalImageFormatInfo::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let info = vk::PhysicalDeviceImageFormatInfo2::default()
            .format(vk_format)
            .ty(vk::ImageType::TYPE_2D)
            .tiling(vk::ImageTiling::LINEAR)
            .usage(vk_usage)
            .push_next(&mut ext_info);
        let mut ext_props = vk::ExternalImageFormatProperties::default();
        let mut props = vk::ImageFormatProperties2::default().push_next(&mut ext_props);
        instance
            .get_physical_device_image_format_properties2(phys, &info, &mut props)
            .map_err(|e| format!("linear {vk_format:?} with {vk_usage:?} is unsupported: {e}"))?;
        let max = props.image_format_properties.max_extent;
        if !ext_props
            .external_memory_properties
            .external_memory_features
            .contains(vk::ExternalMemoryFeatureFlags::EXPORTABLE)
        {
            return Err("driver can't export this image as a DMA-BUF".into());
        }
        if width > max.width || height > max.height {
            return Err(format!("{width}x{height} exceeds linear max {max:?}"));
        }
    }

    let mut ext_image_info = vk::ExternalMemoryImageCreateInfo::default()
        .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let image_info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(vk_format)
        .extent(vk::Extent3D { width, height, depth: 1 })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::LINEAR)
        .usage(vk_usage)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .push_next(&mut ext_image_info);

    let image = raw
        .create_image(&image_info, None)
        .map_err(|e| format!("vkCreateImage: {e}"))?;

    let req = raw.get_image_memory_requirements(image);
    let mem_props = instance.get_physical_device_memory_properties(phys);
    let mem_types = mem_props.memory_types_as_slice();
    let pick = |flags: vk::MemoryPropertyFlags| {
        (0..mem_types.len() as u32).find(|&i| {
            req.memory_type_bits & (1 << i) != 0
                && mem_types[i as usize].property_flags.contains(flags)
        })
    };
    let Some(mem_type) = pick(vk::MemoryPropertyFlags::DEVICE_LOCAL)
        .or_else(|| pick(vk::MemoryPropertyFlags::empty()))
    else {
        raw.destroy_image(image, None);
        return Err("no compatible memory type".into());
    };

    let mut export_info = vk::ExportMemoryAllocateInfo::default()
        .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let mut dedicated_info = vk::MemoryDedicatedAllocateInfo::default().image(image);
    let alloc_info = vk::MemoryAllocateInfo::default()
        .allocation_size(req.size)
        .memory_type_index(mem_type)
        .push_next(&mut export_info)
        .push_next(&mut dedicated_info);

    let memory = match raw.allocate_memory(&alloc_info, None) {
        Ok(m) => m,
        Err(e) => {
            raw.destroy_image(image, None);
            return Err(format!("vkAllocateMemory: {e}"));
        }
    };

    if let Err(e) = raw.bind_image_memory(image, memory, 0) {
        raw.destroy_image(image, None);
        raw.free_memory(memory, None);
        return Err(format!("vkBindImageMemory: {e}"));
    }

    let fd_loader = ash::khr::external_memory_fd::Device::new(instance, &raw);
    let fd = match fd_loader.get_memory_fd(
        &vk::MemoryGetFdInfoKHR::default()
            .memory(memory)
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT),
    ) {
        Ok(fd) => fd,
        Err(e) => {
            raw.destroy_image(image, None);
            raw.free_memory(memory, None);
            return Err(format!("vkGetMemoryFdKHR: {e}"));
        }
    };

    let layout = raw.get_image_subresource_layout(
        image,
        vk::ImageSubresource {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            mip_level: 0,
            array_layer: 0,
        },
    );

    let label = string_view_into_label(descriptor.label);
    let size = wgt::Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    };

    let hal_desc = hal::TextureDescriptor {
        label: label.as_deref(),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgt::TextureDimension::D2,
        format,
        usage: hal_usage,
        memory_flags: hal::MemoryFlags::empty(),
        view_formats: vec![],
    };

    let drop_device = raw.clone();
    let hal_texture = hal_device.texture_from_raw(
        image,
        &hal_desc,
        Some(Box::new(move || {
            drop_device.destroy_image(image, None);
            drop_device.free_memory(memory, None);
        })),
        hal::vulkan::TextureMemory::External,
    );
    drop(hal_device);

    let desc = wgt::TextureDescriptor {
        label,
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgt::TextureDimension::D2,
        format,
        usage,
        view_formats: vec![],
    };

    let (texture_id, error) =
        context.create_texture_from_hal(Box::new(hal_texture), device.id, &desc, None);
    if let Some(cause) = error {
        drop(std::os::fd::OwnedFd::from_raw_fd(fd));
        context.texture_drop(texture_id);
        return Err(format!("create_texture_from_hal: {cause}"));
    }

    *out_info = WGPUNukDmaBufInfo {
        fd,
        stride: layout.row_pitch as u32,
        offset: layout.offset,
        size: req.size,
        modifier: DRM_FORMAT_MOD_LINEAR,
    };

    Ok(Arc::into_raw(Arc::new(WGPUTextureImpl {
        context: context.clone(),
        id: texture_id,
        error_sink: device.error_sink.clone(),
        surface_id: None,
        has_surface_presented: Arc::default(),
        data: TextureData {
            usage: descriptor.usage,
            dimension: descriptor.dimension,
            size: descriptor.size,
            format: descriptor.format,
            mip_level_count: 1,
            sample_count: 1,
        },
    })))
}
