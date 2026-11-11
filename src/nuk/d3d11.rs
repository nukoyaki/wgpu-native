use crate::{conv, native, utils::string_view_into_label, TextureData, WGPUTextureImpl};
use std::{ffi::c_void, sync::Arc};

#[no_mangle]
pub unsafe extern "C" fn wgpuNukDeviceImportD3D11SharedTexture(
    device: native::WGPUDevice,
    descriptor: Option<&native::WGPUTextureDescriptor>,
    nt_handle: *mut c_void,
) -> native::WGPUTexture {
    match import(device, descriptor, nt_handle) {
        Ok(texture) => texture,
        Err(msg) => {
            log::error!("wgpuNukDeviceImportD3D11SharedTexture: {msg}");
            std::ptr::null()
        }
    }
}

unsafe fn import(
    device: native::WGPUDevice,
    descriptor: Option<&native::WGPUTextureDescriptor>,
    nt_handle: *mut c_void,
) -> Result<native::WGPUTexture, String> {
    let device = device.as_ref().ok_or("invalid device")?;
    let descriptor = descriptor.ok_or("invalid descriptor")?;
    if nt_handle.is_null() {
        return Err("NULL handle".into());
    }
    let context = &device.context;

    let format = conv::map_texture_format(descriptor.format).ok_or("invalid texture format")?;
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
    let usage: wgt::TextureUsages =
        conv::from_u64_bits(descriptor.usage).ok_or("invalid texture usage")?;

    let size = wgt::Extent3d {
        width: descriptor.size.width,
        height: descriptor.size.height,
        depth_or_array_layers: 1,
    };
    let label = string_view_into_label(descriptor.label);

    let hal_texture: Box<dyn hal::DynTexture> =
        if let Some(hal_device) = context.device_as_hal::<hal::api::Vulkan>(device.id) {
            Box::new(vulkan::import(&hal_device, format, size, usage, label.as_deref(), nt_handle)?)
        } else if let Some(hal_device) = context.device_as_hal::<hal::api::Dx12>(device.id) {
            Box::new(dx12::import(&hal_device, format, size, nt_handle)?)
        } else {
            return Err("only the Vulkan and DX12 backends are supported".into());
        };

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

    let (texture_id, error) = context.create_texture_from_hal(hal_texture, device.id, &desc, None);
    if let Some(cause) = error {
        context.texture_drop(texture_id);
        return Err(format!("create_texture_from_hal: {cause}"));
    }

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

mod vulkan {
    use ash::vk;
    use std::ffi::c_void;

    pub unsafe fn import(
        hal_device: &hal::vulkan::Device,
        format: wgt::TextureFormat,
        size: wgt::Extent3d,
        usage: wgt::TextureUsages,
        label: Option<&str>,
        nt_handle: *mut c_void,
    ) -> Result<hal::vulkan::Texture, String> {
        if !hal_device
            .enabled_device_extensions()
            .contains(&ash::khr::external_memory_win32::NAME)
        {
            return Err("VK_KHR_external_memory_win32 is not enabled".into());
        }

        let vk_format = match format {
            wgt::TextureFormat::Rgba8Unorm => vk::Format::R8G8B8A8_UNORM,
            wgt::TextureFormat::Rgba8UnormSrgb => vk::Format::R8G8B8A8_SRGB,
            wgt::TextureFormat::Bgra8Unorm => vk::Format::B8G8R8A8_UNORM,
            wgt::TextureFormat::Bgra8UnormSrgb => vk::Format::B8G8R8A8_SRGB,
            other => return Err(format!("unsupported format {other:?}")),
        };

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

        let raw = hal_device.raw_device().clone();
        let instance = hal_device.shared_instance().raw_instance();
        let phys = hal_device.raw_physical_device();

        let mut ext_image_info = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::D3D11_TEXTURE);
        let image_info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk_format)
            .extent(vk::Extent3D {
                width: size.width,
                height: size.height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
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

        let mut dedicated_info = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let mut import_info = vk::ImportMemoryWin32HandleInfoKHR::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::D3D11_TEXTURE)
            .handle(nt_handle as _);
        // ash has no push_next for ImportMemoryWin32HandleInfoKHR
        import_info.p_next = <*const _>::cast(&mut dedicated_info);
        let alloc_info = vk::MemoryAllocateInfo::default()
            .allocation_size(req.size)
            .memory_type_index(mem_type)
            .push_next(&mut import_info);

        let memory = match raw.allocate_memory(&alloc_info, None) {
            Ok(m) => m,
            Err(e) => {
                raw.destroy_image(image, None);
                return Err(format!("vkAllocateMemory (D3D11 import): {e}"));
            }
        };

        if let Err(e) = raw.bind_image_memory(image, memory, 0) {
            raw.destroy_image(image, None);
            raw.free_memory(memory, None);
            return Err(format!("vkBindImageMemory: {e}"));
        }

        let hal_desc = hal::TextureDescriptor {
            label,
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
        Ok(hal_device.texture_from_raw(
            image,
            &hal_desc,
            Some(Box::new(move || {
                drop_device.destroy_image(image, None);
                drop_device.free_memory(memory, None);
            })),
            hal::vulkan::TextureMemory::External,
        ))
    }
}

mod dx12 {
    use std::ffi::c_void;
    use windows::Win32::{Foundation::HANDLE, Graphics::Direct3D12::ID3D12Resource};

    pub unsafe fn import(
        hal_device: &hal::dx12::Device,
        format: wgt::TextureFormat,
        size: wgt::Extent3d,
        nt_handle: *mut c_void,
    ) -> Result<hal::dx12::Texture, String> {
        let mut resource: Option<ID3D12Resource> = None;
        hal_device
            .raw_device()
            .OpenSharedHandle(HANDLE(nt_handle), &mut resource)
            .map_err(|e| format!("ID3D12Device::OpenSharedHandle: {e}"))?;
        let resource = resource.ok_or("OpenSharedHandle returned no resource")?;

        Ok(hal::dx12::Device::texture_from_raw(
            resource,
            format,
            wgt::TextureDimension::D2,
            size,
            1,
            1,
        ))
    }
}
