//! A flip-model swap chain on a window; the capture pipeline copies each
//! frame into its back buffer, or draws a converted one there, and presents
//! immediately.

use windows::core::Interface;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11RenderTargetView, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIDevice, IDXGIFactory2, IDXGIFactory5, IDXGISwapChain1, DXGI_FEATURE_PRESENT_ALLOW_TEARING,
    DXGI_MWA_NO_ALT_ENTER, DXGI_MWA_NO_PRINT_SCREEN, DXGI_MWA_NO_WINDOW_CHANGES, DXGI_PRESENT,
    DXGI_PRESENT_ALLOW_TEARING, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
    DXGI_USAGE_RENDER_TARGET_OUTPUT,
};

pub struct GpuSurface {
    /// The device's immediate context, fetched once: asking the device for
    /// it on every present is a reference-counted COM round trip per frame.
    context: ID3D11DeviceContext,
    swap_chain: IDXGISwapChain1,
    buffer: ID3D11Texture2D,
    target: ID3D11RenderTargetView,
    /// DXGI_FEATURE_PRESENT_ALLOW_TEARING reported support at creation time;
    /// a sync-0 present passes DXGI_PRESENT_ALLOW_TEARING only when this is set.
    allow_tearing: bool,
}

impl GpuSurface {
    pub fn new(
        device: &ID3D11Device,
        window: HWND,
        width: u32,
        height: u32,
    ) -> windows::core::Result<GpuSurface> {
        let dxgi: IDXGIDevice = device.cast()?;
        let adapter = unsafe { dxgi.GetAdapter()? };
        let factory: IDXGIFactory2 = unsafe { adapter.GetParent()? };
        // A sync-0 flip present may only tear where the display reports support;
        // query once so present() can pass the flag (Microsoft's guidance for
        // low-latency sync-0 apps). An older factory or a failed query leaves it
        // off — exactly the behaviour before this query existed.
        let allow_tearing = match factory.cast::<IDXGIFactory5>() {
            Ok(factory5) => {
                let mut supported = 0i32;
                let result = unsafe {
                    factory5.CheckFeatureSupport(
                        DXGI_FEATURE_PRESENT_ALLOW_TEARING,
                        &mut supported as *mut i32 as *mut std::ffi::c_void,
                        std::mem::size_of::<i32>() as u32,
                    )
                };
                result.is_ok() && supported != 0
            }
            Err(_) => false,
        };
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: width,
            Height: height,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: if allow_tearing {
                DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32
            } else {
                0
            },
        };
        let swap_chain =
            unsafe { factory.CreateSwapChainForHwnd(device, window, &desc, None, None)? };
        unsafe {
            factory.MakeWindowAssociation(
                window,
                DXGI_MWA_NO_WINDOW_CHANGES | DXGI_MWA_NO_ALT_ENTER | DXGI_MWA_NO_PRINT_SCREEN,
            )?
        };
        let buffer: ID3D11Texture2D = unsafe { swap_chain.GetBuffer(0)? };
        let mut target = None;
        unsafe { device.CreateRenderTargetView(&buffer, None, Some(&mut target))? };
        Ok(GpuSurface {
            context: unsafe { device.GetImmediateContext()? },
            swap_chain,
            buffer,
            target: target.expect("created"),
            allow_tearing,
        })
    }

    /// SyncInterval 0 with the tearing flag only where the display reports
    /// support — see `GpuSurface::allow_tearing`.
    fn present_flags(&self) -> DXGI_PRESENT {
        DXGI_PRESENT(if self.allow_tearing {
            DXGI_PRESENT_ALLOW_TEARING.0
        } else {
            0
        })
    }

    /// Copy `image` (same size and format as the back buffer) and present.
    pub fn present(&self, image: &ID3D11Texture2D) -> windows::core::Result<()> {
        unsafe { self.context.CopyResource(&self.buffer, image) };
        unsafe { self.swap_chain.Present(0, self.present_flags()) }.ok()
    }

    /// The back buffer as a render target, for a frame that is drawn into
    /// it and shown with [`GpuSurface::present_drawn`]. The view is of
    /// buffer 0, which in a flip-model swap chain is the back buffer of
    /// every frame; it must not be bound when the frame is presented.
    pub fn target(&self) -> &ID3D11RenderTargetView {
        &self.target
    }

    /// Present what was drawn into [`GpuSurface::target`], all of it: a
    /// flip-model back buffer holds an older frame, not the last one.
    pub fn present_drawn(&self) -> windows::core::Result<()> {
        unsafe { self.swap_chain.Present(0, self.present_flags()) }.ok()
    }

    /// Fill with a solid colour and present (diagnostics).
    pub fn clear(&self, rgb: [u8; 3]) -> windows::core::Result<()> {
        let color = [
            rgb[0] as f32 / 255.0,
            rgb[1] as f32 / 255.0,
            rgb[2] as f32 / 255.0,
            1.0,
        ];
        unsafe { self.context.ClearRenderTargetView(&self.target, &color) };
        unsafe { self.swap_chain.Present(0, self.present_flags()) }.ok()
    }
}
