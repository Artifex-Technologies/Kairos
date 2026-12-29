//! The present modes a game names besides the one a swapchain is made with (swapchain maintenance): the list a swapchain may switch
//! between, and the mode of each frame. Both structures hang in a chain (`pNext`) of the game's, which is read, never written: what
//! comes before the modes is copied, and the rest stays where it is.

use ash::vk;
use std::ffi::c_void;
use std::mem::size_of;

type Type = vk::StructureType;

/// VkSwapchainPresentModesCreateInfoKHR and VkSwapchainPresentModeInfoKHR: they differ in nothing but the type.
#[repr(C)]
struct Modes {
    s_type: Type,
    p_next: *const c_void,
    count: u32,
    modes: *const vk::PresentModeKHR,
}

/// A chain with other present modes than the game's. It is to live as long as `first` is used, and no longer than the game's.
pub struct Chain {
    pub first: *const c_void,
    _before: Vec<Box<[usize]>>,
    _modes: Box<(Modes, Vec<vk::PresentModeKHR>)>,
}

/// How large the structures are that may come before the modes, for a swapchain and for a present (of the specification 1.4.370; those
/// that ash does not know yet by their number).
fn size(t: Type) -> Option<usize> {
    Some(match t.as_raw() {
        // VkPresentId2KHR and VkPresentTimingsInfoEXT: a count and a pointer, as here
        1000479001 | 1000208003 => size_of::<Modes>(),
        _ => match t {
            Type::DEVICE_GROUP_SWAPCHAIN_CREATE_INFO_KHR => size_of::<vk::DeviceGroupSwapchainCreateInfoKHR>(),
            Type::IMAGE_COMPRESSION_CONTROL_EXT => size_of::<vk::ImageCompressionControlEXT>(),
            Type::IMAGE_FORMAT_LIST_CREATE_INFO => size_of::<vk::ImageFormatListCreateInfo>(),
            Type::SURFACE_FULL_SCREEN_EXCLUSIVE_INFO_EXT => size_of::<vk::SurfaceFullScreenExclusiveInfoEXT>(),
            Type::SWAPCHAIN_COUNTER_CREATE_INFO_EXT => size_of::<vk::SwapchainCounterCreateInfoEXT>(),
            Type::SWAPCHAIN_DISPLAY_NATIVE_HDR_CREATE_INFO_AMD => size_of::<vk::SwapchainDisplayNativeHdrCreateInfoAMD>(),
            Type::SWAPCHAIN_LATENCY_CREATE_INFO_NV => size_of::<vk::SwapchainLatencyCreateInfoNV>(),
            Type::SWAPCHAIN_PRESENT_BARRIER_CREATE_INFO_NV => size_of::<vk::SwapchainPresentBarrierCreateInfoNV>(),
            Type::SWAPCHAIN_PRESENT_SCALING_CREATE_INFO_EXT => size_of::<vk::SwapchainPresentScalingCreateInfoEXT>(),
            Type::DEVICE_GROUP_PRESENT_INFO_KHR => size_of::<vk::DeviceGroupPresentInfoKHR>(),
            Type::DISPLAY_PRESENT_INFO_KHR => size_of::<vk::DisplayPresentInfoKHR>(),
            Type::FRAME_BOUNDARY_EXT => size_of::<vk::FrameBoundaryEXT>(),
            Type::PRESENT_ID_KHR => size_of::<vk::PresentIdKHR>(),
            Type::PRESENT_REGIONS_KHR => size_of::<vk::PresentRegionsKHR>(),
            Type::PRESENT_TIMES_INFO_GOOGLE => size_of::<vk::PresentTimesInfoGOOGLE>(),
            Type::SWAPCHAIN_PRESENT_FENCE_INFO_EXT => size_of::<vk::SwapchainPresentFenceInfoEXT>(),
            _ => return None,
        },
    })
}

/// Whether a chain has VkImageUsageFlags2CreateInfoKHR, which counts in place of a swapchain's `image_usage`.
pub unsafe fn has_other_usage(mut p: *const c_void) -> bool {
    while !p.is_null() {
        let s = &*(p as *const vk::BaseInStructure<'_>);
        if s.s_type.as_raw() == 1000668002 {
            return true;
        }
        p = s.p_next as *const c_void;
    }
    false
}

/// The chain from `first` on with other modes in its structure of the type `kind`: `change` gets the game's. None when the chain has
/// no such structure, and an error with the type of the one in front of it whose size is not known.
pub unsafe fn changed(
    first: *const c_void,
    kind: Type,
    change: impl FnOnce(&[vk::PresentModeKHR]) -> Vec<vk::PresentModeKHR>,
) -> Result<Option<Chain>, Type> {
    let after = |p: *const c_void| (*(p as *const vk::BaseInStructure<'_>)).p_next as *const c_void;
    let kind_of = |p: *const c_void| (*(p as *const vk::BaseInStructure<'_>)).s_type;
    let mut at = first;
    while !at.is_null() && kind_of(at) != kind {
        at = after(at);
    }
    if at.is_null() {
        return Ok(None);
    }
    let theirs = &*(at as *const Modes);
    let modes = change(match theirs.count {
        0 => &[],
        n => std::slice::from_raw_parts(theirs.modes, n as usize),
    });
    let mut mine = Box::new((Modes { s_type: kind, p_next: theirs.p_next, count: modes.len() as u32, modes: std::ptr::null() }, modes));
    mine.0.modes = mine.1.as_ptr();
    let mut before: Vec<Box<[usize]>> = vec![];
    let mut p = first;
    while p != at {
        let words = size(kind_of(p)).ok_or(kind_of(p))? / size_of::<usize>();
        before.push(std::slice::from_raw_parts(p as *const usize, words).into());
        p = after(p);
    }
    let mut next = &mine.0 as *const Modes as *const c_void;
    for copy in before.iter_mut().rev() {
        (*(copy.as_mut_ptr() as *mut vk::BaseInStructure<'_>)).p_next = next as *const _;
        next = copy.as_ptr() as *const c_void;
    }
    Ok(Some(Chain { first: next, _before: before, _modes: mine }))
}
