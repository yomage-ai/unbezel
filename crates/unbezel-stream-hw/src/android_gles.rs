//! Android NDK EGL 1.4 + OpenGL ES 3.0 zero-copy `HybridAdaptive` GPU presenter (`minSdk = 26`).
//!
//! - Renders directly into a `SurfaceView`'s `ANativeWindow` using a dedicated EGL/GLES3 context.
//! - Implements single-pass GLES3 `HybridAdaptive` compositing:
//!   - `samplerExternalOES` zero-copy video texture (from `SurfaceTexture.updateTexImage()`) OR
//!     bi-planar NV12 / I420 / RGBA8 2D textures;
//!   - `R8UI` (`usampler2D`) lossless tile mask (`mask == 0` preserves bit-exact lossless pixels);
//!   - Incremental dirty-rect `glTexSubImage2D` (`GL_UNPACK_ROW_LENGTH`) lossless uploads;
//!   - AMD `FidelityFX` Contrast-Adaptive Sharpening (CAS);
//!   - GPU `ViewportTransform` (1.0x-4.0x zoom/pan), GPU 2.2x circular precision loupe with soft
//!     anti-aliased ring, and GPU 120 Hz hardware cursor alpha-blended overlay (zero upload on move).
//! - Implements on-demand single-frame offscreen FBO + PBO (`GL_PIXEL_PACK_BUFFER`) readback
//!   (`read_last_frame_bgra_into`) during motion -> still transitions so Android runs full 0-error
//!   `HybridAdaptive`.
//! - `detach_sync()` atomically fences GPU submits, calls `glFinish()`, `eglMakeCurrent(NO_SURFACE)`,
//!   `eglDestroySurface`, and `ANativeWindow_release` before returning (`NoGpuSubmitAfterDetach`,
//!   eliminating `BufferQueue abandoned`).

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::android::{AndroidSurface, AndroidSurfaceBacking};
use crate::error::{HwError, HwResult};
use crate::mobile::{
    CursorUploadAction, CursorUploadCache, DirtyUploadPlan, MobileSurfacePresenter,
    plan_dirty_rect_upload,
};
use crate::types::{
    DirtyRect, FrameSurface, GpuComposeTiming, HardwareCursorOverlay, MobileNativeSurface,
    PixelFormat, ViewportTransform, monotonic_now_us,
};
use crate::win_present::{HybridOverlayInput, sanitize_cas_sharpness};

#[allow(
    unsafe_code,
    clippy::cast_possible_wrap,
    clippy::too_many_lines,
    clippy::unnecessary_cast
)]
mod ffi {
    use std::ffi::{CStr, c_char, c_uint, c_void};
    use std::ptr::{self, NonNull};

    use crate::error::{HwError, HwResult};
    use crate::types::DirtyRect;

    type EGLDisplay = *mut c_void;
    type EGLConfig = *mut c_void;
    type EGLContext = *mut c_void;
    type EGLSurface = *mut c_void;
    type EGLNativeWindowType = *mut c_void;
    type EGLint = i32;
    type EGLBoolean = u32;

    type GLuint = u32;
    type GLint = i32;
    type GLenum = u32;
    type GLsizei = i32;
    type GLsizeiptr = isize;
    type GLintptr = isize;
    type GLbitfield = u32;
    type GLboolean = u8;

    const EGL_DEFAULT_DISPLAY: *mut c_void = ptr::null_mut();
    const EGL_NO_DISPLAY: EGLDisplay = ptr::null_mut();
    const EGL_NO_CONTEXT: EGLContext = ptr::null_mut();
    const EGL_NO_SURFACE: EGLSurface = ptr::null_mut();
    const EGL_NONE: EGLint = 0x3038;
    const EGL_RED_SIZE: EGLint = 0x3024;
    const EGL_GREEN_SIZE: EGLint = 0x3023;
    const EGL_BLUE_SIZE: EGLint = 0x3022;
    const EGL_ALPHA_SIZE: EGLint = 0x3021;
    const EGL_SURFACE_TYPE: EGLint = 0x3033;
    const EGL_WINDOW_BIT: EGLint = 0x0004;
    const EGL_RENDERABLE_TYPE: EGLint = 0x3040;
    const EGL_OPENGL_ES3_BIT: EGLint = 0x0040;
    const EGL_CONTEXT_CLIENT_VERSION: EGLint = 0x3098;
    const EGL_WIDTH: EGLint = 0x3057;
    const EGL_HEIGHT: EGLint = 0x3056;

    const GL_TEXTURE_2D: GLenum = 0x0DE1;
    const GL_TEXTURE_EXTERNAL_OES: GLenum = 0x8D65;
    const GL_TEXTURE0: GLenum = 0x84C0;
    const GL_TEXTURE_MIN_FILTER: GLenum = 0x2801;
    const GL_TEXTURE_MAG_FILTER: GLenum = 0x2800;
    const GL_TEXTURE_WRAP_S: GLenum = 0x2802;
    const GL_TEXTURE_WRAP_T: GLenum = 0x2803;
    const GL_NEAREST: GLint = 0x2600;
    const GL_LINEAR: GLint = 0x2601;
    const GL_CLAMP_TO_EDGE: GLint = 0x812F;
    const GL_RGBA: GLenum = 0x1908;
    const GL_RGBA8: GLenum = 0x8058;
    const GL_RED: GLenum = 0x1903;
    const GL_R8: GLenum = 0x8229;
    const GL_RG: GLenum = 0x8227;
    const GL_RG8: GLenum = 0x822B;
    const GL_RED_INTEGER: GLenum = 0x8D94;
    const GL_R8UI: GLenum = 0x8232;
    const GL_UNSIGNED_BYTE: GLenum = 0x1401;
    const GL_UNPACK_ALIGNMENT: GLenum = 0x0CF5;
    const GL_UNPACK_ROW_LENGTH: GLenum = 0x0CF2;
    const GL_PACK_ALIGNMENT: GLenum = 0x0D05;
    const GL_VERTEX_SHADER: GLenum = 0x8B31;
    const GL_FRAGMENT_SHADER: GLenum = 0x8B30;
    const GL_COMPILE_STATUS: GLenum = 0x8B81;
    const GL_LINK_STATUS: GLenum = 0x8B82;
    const GL_TRIANGLES: GLenum = 0x0004;
    const GL_COLOR_BUFFER_BIT: GLbitfield = 0x0000_4000;
    const GL_FRAMEBUFFER: GLenum = 0x8D40;
    const GL_COLOR_ATTACHMENT0: GLenum = 0x8CE0;
    const GL_FRAMEBUFFER_COMPLETE: GLenum = 0x8CD5;
    const GL_PIXEL_PACK_BUFFER: GLenum = 0x88EB;
    const GL_STREAM_READ: GLenum = 0x88E1;
    const GL_MAP_READ_BIT: GLbitfield = 0x0001;

    #[repr(C)]
    struct ANativeWindow {
        _private: [u8; 0],
    }

    unsafe extern "C" {
        fn ANativeWindow_acquire(window: *mut ANativeWindow);
        fn ANativeWindow_release(window: *mut ANativeWindow);

        fn eglGetDisplay(display_id: *mut c_void) -> EGLDisplay;
        fn eglInitialize(dpy: EGLDisplay, major: *mut EGLint, minor: *mut EGLint) -> EGLBoolean;
        fn eglChooseConfig(
            dpy: EGLDisplay,
            attrib_list: *const EGLint,
            configs: *mut EGLConfig,
            config_size: EGLint,
            num_config: *mut EGLint,
        ) -> EGLBoolean;
        fn eglCreateContext(
            dpy: EGLDisplay,
            config: EGLConfig,
            share_context: EGLContext,
            attrib_list: *const EGLint,
        ) -> EGLContext;
        fn eglCreateWindowSurface(
            dpy: EGLDisplay,
            config: EGLConfig,
            win: EGLNativeWindowType,
            attrib_list: *const EGLint,
        ) -> EGLSurface;
        fn eglMakeCurrent(
            dpy: EGLDisplay,
            draw: EGLSurface,
            read: EGLSurface,
            ctx: EGLContext,
        ) -> EGLBoolean;
        fn eglSwapBuffers(dpy: EGLDisplay, surface: EGLSurface) -> EGLBoolean;
        fn eglDestroySurface(dpy: EGLDisplay, surface: EGLSurface) -> EGLBoolean;
        fn eglDestroyContext(dpy: EGLDisplay, ctx: EGLContext) -> EGLBoolean;
        fn eglTerminate(dpy: EGLDisplay) -> EGLBoolean;
        fn eglQuerySurface(
            dpy: EGLDisplay,
            surface: EGLSurface,
            attribute: EGLint,
            value: *mut EGLint,
        ) -> EGLBoolean;

        fn glViewport(x: GLint, y: GLint, width: GLsizei, height: GLsizei);
        fn glClearColor(r: f32, g: f32, b: f32, a: f32);
        fn glClear(mask: GLbitfield);
        fn glFinish();
        fn glGenVertexArrays(n: GLsizei, arrays: *mut GLuint);
        fn glDeleteVertexArrays(n: GLsizei, arrays: *const GLuint);
        fn glBindVertexArray(array: GLuint);
        fn glGenTextures(n: GLsizei, textures: *mut GLuint);
        fn glDeleteTextures(n: GLsizei, textures: *const GLuint);
        fn glActiveTexture(texture: GLenum);
        fn glBindTexture(target: GLenum, texture: GLuint);
        fn glTexParameteri(target: GLenum, pname: GLenum, param: GLint);
        fn glPixelStorei(pname: GLenum, param: GLint);
        fn glTexImage2D(
            target: GLenum,
            level: GLint,
            internalformat: GLint,
            width: GLsizei,
            height: GLsizei,
            border: GLint,
            format: GLenum,
            ty: GLenum,
            pixels: *const c_void,
        );
        fn glTexSubImage2D(
            target: GLenum,
            level: GLint,
            xoffset: GLint,
            yoffset: GLint,
            width: GLsizei,
            height: GLsizei,
            format: GLenum,
            ty: GLenum,
            pixels: *const c_void,
        );
        fn glCreateShader(ty: GLenum) -> GLuint;
        fn glShaderSource(
            shader: GLuint,
            count: GLsizei,
            string: *const *const c_char,
            length: *const GLint,
        );
        fn glCompileShader(shader: GLuint);
        fn glGetShaderiv(shader: GLuint, pname: GLenum, params: *mut GLint);
        fn glGetShaderInfoLog(
            shader: GLuint,
            buf_size: GLsizei,
            length: *mut GLsizei,
            info_log: *mut c_char,
        );
        fn glDeleteShader(shader: GLuint);
        fn glCreateProgram() -> GLuint;
        fn glAttachShader(program: GLuint, shader: GLuint);
        fn glLinkProgram(program: GLuint);
        fn glGetProgramiv(program: GLuint, pname: GLenum, params: *mut GLint);
        fn glGetProgramInfoLog(
            program: GLuint,
            buf_size: GLsizei,
            length: *mut GLsizei,
            info_log: *mut c_char,
        );
        fn glDeleteProgram(program: GLuint);
        fn glUseProgram(program: GLuint);
        fn glGetUniformLocation(program: GLuint, name: *const c_char) -> GLint;
        fn glUniform1i(location: GLint, v0: GLint);
        fn glUniform1ui(location: GLint, v0: c_uint);
        fn glUniform1f(location: GLint, v0: f32);
        fn glUniform2f(location: GLint, v0: f32, v1: f32);
        fn glUniform3f(location: GLint, v0: f32, v1: f32, v2: f32);
        fn glUniform4f(location: GLint, v0: f32, v1: f32, v2: f32, v3: f32);
        fn glUniformMatrix4fv(
            location: GLint,
            count: GLsizei,
            transpose: GLboolean,
            value: *const f32,
        );
        fn glDrawArrays(mode: GLenum, first: GLint, count: GLsizei);

        fn glGenFramebuffers(n: GLsizei, framebuffers: *mut GLuint);
        fn glDeleteFramebuffers(n: GLsizei, framebuffers: *const GLuint);
        fn glBindFramebuffer(target: GLenum, framebuffer: GLuint);
        fn glFramebufferTexture2D(
            target: GLenum,
            attachment: GLenum,
            textarget: GLenum,
            texture: GLuint,
            level: GLint,
        );
        fn glCheckFramebufferStatus(target: GLenum) -> GLenum;
        fn glGenBuffers(n: GLsizei, buffers: *mut GLuint);
        fn glDeleteBuffers(n: GLsizei, buffers: *const GLuint);
        fn glBindBuffer(target: GLenum, buffer: GLuint);
        fn glBufferData(target: GLenum, size: GLsizeiptr, data: *const c_void, usage: GLenum);
        fn glReadPixels(
            x: GLint,
            y: GLint,
            width: GLsizei,
            height: GLsizei,
            format: GLenum,
            ty: GLenum,
            pixels: *mut c_void,
        );
        fn glMapBufferRange(
            target: GLenum,
            offset: GLintptr,
            length: GLsizeiptr,
            access: GLbitfield,
        ) -> *mut c_void;
        fn glUnmapBuffer(target: GLenum) -> GLboolean;
    }

    const VERTEX_SHADER_SRC: &CStr = c"#version 300 es
out vec2 vUv;
void main() {
    vec2 uv = vec2((gl_VertexID == 1) ? 2.0 : 0.0, (gl_VertexID == 2) ? 2.0 : 0.0);
    vUv = uv;
    gl_Position = vec4(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
}
";

    /// Single-pass GLES3 Hybrid + CAS + Zoom/Pan + 2.2x Circular Loupe + 120Hz Hardware Cursor
    /// fragment shader for planar / RGBA8 textures (`uMode`: 0=RGBA8, 1=NV12, 2=I420).
    const FRAGMENT_PLANAR_SRC: &CStr = c"#version 300 es
precision highp float;
precision highp int;
precision highp usampler2D;

in vec2 vUv;
out vec4 outColor;

uniform sampler2D uPlane0;
uniform sampler2D uPlane1;
uniform sampler2D uPlane2;
uniform sampler2D uLosslessTex;
uniform usampler2D uMaskTex;
uniform sampler2D uCursorTex;

uniform uint uMode;
uniform uint uHasMask;
uniform uint uTileSize;
uniform uint uMaskCols;
uniform uint uMaskRows;
uniform float uCasSharpness;
uniform vec4 uViewportProj; // (u_scale, v_scale, u_offset, v_offset)
uniform vec2 uSrcSize;
uniform vec2 uDstSize;
uniform uint uMagnifierActive;
uniform vec3 uMagnifier;    // (mag_x, mag_y, mag_zoom)
uniform uint uCursorVisible;
uniform vec4 uCursorPosHot; // (cx, cy, hx, hy)
uniform vec2 uCursorSize;
uniform vec3 uBackdrop;

vec3 sampleVideoRaw(vec2 uv) {
    vec2 clamped = clamp(uv, vec2(0.0), vec2(1.0));
    if (uMode == 0u) {
        return texture(uPlane0, clamped).rgb;
    }
    float y = texture(uPlane0, clamped).r * 255.0 - 16.0;
    float u;
    float v;
    if (uMode == 1u) {
        vec2 uvSample = texture(uPlane1, clamped).rg;
        u = uvSample.x * 255.0 - 128.0;
        v = uvSample.y * 255.0 - 128.0;
    } else {
        u = texture(uPlane1, clamped).r * 255.0 - 128.0;
        v = texture(uPlane2, clamped).r * 255.0 - 128.0;
    }
    float ys = 1192.0 * y;
    float r = (ys + 1836.0 * v) / (1024.0 * 255.0);
    float g = (ys - 218.0 * u - 546.0 * v) / (1024.0 * 255.0);
    float b = (ys + 2163.0 * u) / (1024.0 * 255.0);
    return clamp(vec3(r, g, b), 0.0, 1.0);
}

vec3 sampleDesktopWithCursor(vec2 srcUv) {
    if (srcUv.x < 0.0 || srcUv.x > 1.0 || srcUv.y < 0.0 || srcUv.y > 1.0) {
        return uBackdrop;
    }
    vec2 srcPx = srcUv * uSrcSize;
    vec3 rgb;
    bool useLossless = false;
    if (uHasMask != 0u) {
        uint tx = min(uint(srcPx.x) / max(uTileSize, 1u), max(uMaskCols, 1u) - 1u);
        uint ty = min(uint(srcPx.y) / max(uTileSize, 1u), max(uMaskRows, 1u) - 1u);
        uint m = texelFetch(uMaskTex, ivec2(int(tx), int(ty)), 0).r;
        useLossless = (m == 0u);
    }
    if (useLossless) {
        rgb = texture(uLosslessTex, srcUv).rgb;
    } else {
        rgb = sampleVideoRaw(srcUv);
        if (uCasSharpness > 0.001) {
            vec2 pxStep = 1.0 / max(uSrcSize, vec2(1.0));
            vec3 n = sampleVideoRaw(srcUv + vec2(0.0, -pxStep.y));
            vec3 s = sampleVideoRaw(srcUv + vec2(0.0, pxStep.y));
            vec3 w = sampleVideoRaw(srcUv + vec2(-pxStep.x, 0.0));
            vec3 e = sampleVideoRaw(srcUv + vec2(pxStep.x, 0.0));
            vec3 mn = min(rgb, min(min(n, s), min(w, e)));
            vec3 mx = max(rgb, max(max(n, s), max(w, e)));
            vec3 amp = sqrt(clamp(min(mn, 1.0 - mx) / max(mx, vec3(1e-4)), 0.0, 1.0));
            float peak = -1.0 / mix(8.0, 5.0, clamp(uCasSharpness, 0.0, 1.0));
            vec3 wt = amp * peak;
            rgb = clamp((rgb + wt * (n + s + w + e)) / (1.0 + 4.0 * wt), 0.0, 1.0);
        }
    }
    if (uCursorVisible != 0u && uCursorSize.x > 0.5 && uCursorSize.y > 0.5) {
        vec2 curOrigin = uCursorPosHot.xy - uCursorPosHot.zw;
        vec2 curLocal = srcPx - curOrigin;
        if (curLocal.x >= 0.0 && curLocal.x < uCursorSize.x &&
            curLocal.y >= 0.0 && curLocal.y < uCursorSize.y) {
            vec2 curUv = (curLocal + 0.5) / uCursorSize;
            vec4 cpx = texture(uCursorTex, curUv);
            rgb = mix(rgb, cpx.rgb, clamp(cpx.a, 0.0, 1.0));
        }
    }
    return rgb;
}

void main() {
    vec2 srcUv = vec2(vUv.x * uViewportProj.x + uViewportProj.z,
                      vUv.y * uViewportProj.y + uViewportProj.w);
    vec3 rgb = sampleDesktopWithCursor(srcUv);

    if (uMagnifierActive != 0u) {
        float minDim = min(uDstSize.x, uDstSize.y);
        float radius = clamp(minDim * 0.145, 52.0, 140.0);
        float ringW = max(2.0, minDim * 0.0025);
        vec2 fragPx = vUv * uDstSize;
        float sx = (uMagnifier.x - uViewportProj.z) / max(uViewportProj.x, 1e-5);
        float sy = (uMagnifier.y - uViewportProj.w) / max(uViewportProj.y, 1e-5);
        vec2 centerPx = clamp(
            vec2(sx, sy) * uDstSize,
            vec2(radius + 8.0),
            max(vec2(radius + 8.0), uDstSize - vec2(radius + 8.0))
        );
        float dist = length(fragPx - centerPx);
        float shadowOuter = radius + ringW + 6.0;
        if (dist < shadowOuter) {
            float invMag = 1.0 / max(uMagnifier.z, 1.0);
            vec2 deltaUv = ((fragPx - centerPx) / max(uDstSize, vec2(1.0))) * uViewportProj.xy * invMag;
            vec2 magUv = uMagnifier.xy + deltaUv;
            vec3 magRgb = sampleDesktopWithCursor(magUv);
            float innerMask = 1.0 - smoothstep(radius - 1.0, radius, dist);
            float ringMask = smoothstep(radius - 1.0, radius, dist)
                * (1.0 - smoothstep(radius + ringW - 0.5, radius + ringW + 0.5, dist));
            float shadowMask = (1.0 - smoothstep(radius + ringW, shadowOuter, dist))
                * smoothstep(radius, radius + ringW, dist);
            rgb = mix(rgb, rgb * 0.65, shadowMask * 0.65);
            rgb = mix(rgb, magRgb, innerMask);
            rgb = mix(rgb, vec3(0.95, 0.97, 1.0), ringMask * 0.88);
        }
    }
    outColor = vec4(rgb, 1.0);
}
";

    /// Single-pass GLES3 zero-copy `samplerExternalOES` (`SurfaceTexture`) Hybrid + CAS + Zoom/Loupe/Cursor shader.
    const FRAGMENT_OES_SRC: &CStr = c"#version 300 es
#extension GL_OES_EGL_image_external_essl3 : require
precision highp float;
precision highp int;
precision highp usampler2D;

in vec2 vUv;
out vec4 outColor;

uniform samplerExternalOES uVideoOes;
uniform mat4 uOesTransform;
uniform sampler2D uLosslessTex;
uniform usampler2D uMaskTex;
uniform sampler2D uCursorTex;

uniform uint uHasMask;
uniform uint uTileSize;
uniform uint uMaskCols;
uniform uint uMaskRows;
uniform float uCasSharpness;
uniform vec4 uViewportProj;
uniform vec2 uSrcSize;
uniform vec2 uDstSize;
uniform uint uMagnifierActive;
uniform vec3 uMagnifier;
uniform uint uCursorVisible;
uniform vec4 uCursorPosHot;
uniform vec2 uCursorSize;
uniform vec3 uBackdrop;

vec3 sampleOes(vec2 uv) {
    vec2 clamped = clamp(uv, vec2(0.0), vec2(1.0));
    vec4 t = uOesTransform * vec4(clamped.x, 1.0 - clamped.y, 0.0, 1.0);
    return texture(uVideoOes, clamp(t.xy, vec2(0.0), vec2(1.0))).rgb;
}

vec3 sampleDesktopWithCursor(vec2 srcUv) {
    if (srcUv.x < 0.0 || srcUv.x > 1.0 || srcUv.y < 0.0 || srcUv.y > 1.0) {
        return uBackdrop;
    }
    vec2 srcPx = srcUv * uSrcSize;
    vec3 rgb;
    bool useLossless = false;
    if (uHasMask != 0u) {
        uint tx = min(uint(srcPx.x) / max(uTileSize, 1u), max(uMaskCols, 1u) - 1u);
        uint ty = min(uint(srcPx.y) / max(uTileSize, 1u), max(uMaskRows, 1u) - 1u);
        uint m = texelFetch(uMaskTex, ivec2(int(tx), int(ty)), 0).r;
        useLossless = (m == 0u);
    }
    if (useLossless) {
        rgb = texture(uLosslessTex, srcUv).rgb;
    } else {
        rgb = sampleOes(srcUv);
        if (uCasSharpness > 0.001) {
            vec2 pxStep = 1.0 / max(uSrcSize, vec2(1.0));
            vec3 n = sampleOes(srcUv + vec2(0.0, -pxStep.y));
            vec3 s = sampleOes(srcUv + vec2(0.0, pxStep.y));
            vec3 w = sampleOes(srcUv + vec2(-pxStep.x, 0.0));
            vec3 e = sampleOes(srcUv + vec2(pxStep.x, 0.0));
            vec3 mn = min(rgb, min(min(n, s), min(w, e)));
            vec3 mx = max(rgb, max(max(n, s), max(w, e)));
            vec3 amp = sqrt(clamp(min(mn, 1.0 - mx) / max(mx, vec3(1e-4)), 0.0, 1.0));
            float peak = -1.0 / mix(8.0, 5.0, clamp(uCasSharpness, 0.0, 1.0));
            vec3 wt = amp * peak;
            rgb = clamp((rgb + wt * (n + s + w + e)) / (1.0 + 4.0 * wt), 0.0, 1.0);
        }
    }
    if (uCursorVisible != 0u && uCursorSize.x > 0.5 && uCursorSize.y > 0.5) {
        vec2 curOrigin = uCursorPosHot.xy - uCursorPosHot.zw;
        vec2 curLocal = srcPx - curOrigin;
        if (curLocal.x >= 0.0 && curLocal.x < uCursorSize.x &&
            curLocal.y >= 0.0 && curLocal.y < uCursorSize.y) {
            vec2 curUv = (curLocal + 0.5) / uCursorSize;
            vec4 cpx = texture(uCursorTex, curUv);
            rgb = mix(rgb, cpx.rgb, clamp(cpx.a, 0.0, 1.0));
        }
    }
    return rgb;
}

void main() {
    vec2 srcUv = vec2(vUv.x * uViewportProj.x + uViewportProj.z,
                      vUv.y * uViewportProj.y + uViewportProj.w);
    vec3 rgb = sampleDesktopWithCursor(srcUv);

    if (uMagnifierActive != 0u) {
        float minDim = min(uDstSize.x, uDstSize.y);
        float radius = clamp(minDim * 0.145, 52.0, 140.0);
        float ringW = max(2.0, minDim * 0.0025);
        vec2 fragPx = vUv * uDstSize;
        float sx = (uMagnifier.x - uViewportProj.z) / max(uViewportProj.x, 1e-5);
        float sy = (uMagnifier.y - uViewportProj.w) / max(uViewportProj.y, 1e-5);
        vec2 centerPx = clamp(
            vec2(sx, sy) * uDstSize,
            vec2(radius + 8.0),
            max(vec2(radius + 8.0), uDstSize - vec2(radius + 8.0))
        );
        float dist = length(fragPx - centerPx);
        float shadowOuter = radius + ringW + 6.0;
        if (dist < shadowOuter) {
            float invMag = 1.0 / max(uMagnifier.z, 1.0);
            vec2 deltaUv = ((fragPx - centerPx) / max(uDstSize, vec2(1.0))) * uViewportProj.xy * invMag;
            vec2 magUv = uMagnifier.xy + deltaUv;
            vec3 magRgb = sampleDesktopWithCursor(magUv);
            float innerMask = 1.0 - smoothstep(radius - 1.0, radius, dist);
            float ringMask = smoothstep(radius - 1.0, radius, dist)
                * (1.0 - smoothstep(radius + ringW - 0.5, radius + ringW + 0.5, dist));
            float shadowMask = (1.0 - smoothstep(radius + ringW, shadowOuter, dist))
                * smoothstep(radius, radius + ringW, dist);
            rgb = mix(rgb, rgb * 0.65, shadowMask * 0.65);
            rgb = mix(rgb, magRgb, innerMask);
            rgb = mix(rgb, vec3(0.95, 0.97, 1.0), ringMask * 0.88);
        }
    }
    outColor = vec4(rgb, 1.0);
}
";

    /// Minimal offscreen FBO copy shader for motion -> still 1:1 RGBA readback of `samplerExternalOES`.
    const FRAGMENT_OES_READBACK_SRC: &CStr = c"#version 300 es
#extension GL_OES_EGL_image_external_essl3 : require
precision highp float;
in vec2 vUv;
out vec4 outColor;
uniform samplerExternalOES uVideoOes;
uniform mat4 uOesTransform;
void main() {
    vec4 t = uOesTransform * vec4(vUv.x, 1.0 - vUv.y, 0.0, 1.0);
    outColor = vec4(texture(uVideoOes, clamp(t.xy, vec2(0.0), vec2(1.0))).rgb, 1.0);
}
";

    fn compile_shader(ty: GLenum, src: &CStr) -> HwResult<GLuint> {
        // SAFETY: Valid GLES3 context is current.
        let shader = unsafe { glCreateShader(ty) };
        if shader == 0 {
            return Err(HwError::Surface("glCreateShader returned 0".to_owned()));
        }
        let ptr = src.as_ptr();
        // SAFETY: Valid C string source.
        unsafe {
            glShaderSource(shader, 1, &raw const ptr, ptr::null());
            glCompileShader(shader);
        }
        let mut ok = 0i32;
        // SAFETY: Query compile status.
        unsafe { glGetShaderiv(shader, GL_COMPILE_STATUS, &raw mut ok) };
        if ok == 0 {
            let mut log = [0 as c_char; 512];
            let mut len = 0i32;
            // SAFETY: Query info log and delete failed shader.
            unsafe {
                glGetShaderInfoLog(shader, log.len() as GLsizei, &raw mut len, log.as_mut_ptr());
                glDeleteShader(shader);
            }
            let bytes: Vec<u8> = log[..len.max(0) as usize]
                .iter()
                .map(|&c| c as u8)
                .collect();
            return Err(HwError::Surface(format!(
                "GLES3 shader compile failed: {}",
                String::from_utf8_lossy(&bytes)
            )));
        }
        Ok(shader)
    }

    fn link_program(vs_src: &CStr, fs_src: &CStr) -> HwResult<GLuint> {
        let vs = compile_shader(GL_VERTEX_SHADER, vs_src)?;
        let fs = match compile_shader(GL_FRAGMENT_SHADER, fs_src) {
            Ok(s) => s,
            Err(e) => {
                // SAFETY: Clean up vertex shader.
                unsafe { glDeleteShader(vs) };
                return Err(e);
            }
        };
        // SAFETY: Create and link program.
        let prog = unsafe { glCreateProgram() };
        if prog == 0 {
            unsafe {
                glDeleteShader(vs);
                glDeleteShader(fs);
            }
            return Err(HwError::Surface("glCreateProgram returned 0".to_owned()));
        }
        // SAFETY: Attach, link, and delete intermediate shader objects.
        unsafe {
            glAttachShader(prog, vs);
            glAttachShader(prog, fs);
            glLinkProgram(prog);
            glDeleteShader(vs);
            glDeleteShader(fs);
        }
        let mut ok = 0i32;
        // SAFETY: Check link status.
        unsafe { glGetProgramiv(prog, GL_LINK_STATUS, &raw mut ok) };
        if ok == 0 {
            let mut log = [0 as c_char; 512];
            let mut len = 0i32;
            // SAFETY: Read link log and delete failed program.
            unsafe {
                glGetProgramInfoLog(prog, log.len() as GLsizei, &raw mut len, log.as_mut_ptr());
                glDeleteProgram(prog);
            }
            let bytes: Vec<u8> = log[..len.max(0) as usize]
                .iter()
                .map(|&c| c as u8)
                .collect();
            return Err(HwError::Surface(format!(
                "GLES3 program link failed: {}",
                String::from_utf8_lossy(&bytes)
            )));
        }
        Ok(prog)
    }

    #[derive(Clone, Copy)]
    pub(super) struct DrawParams {
        pub u_scale: f32,
        pub v_scale: f32,
        pub u_offset: f32,
        pub v_offset: f32,
        pub src_w: u32,
        pub src_h: u32,
        pub dst_w: u32,
        pub dst_h: u32,
        pub magnifier_active: bool,
        pub magnifier_x: f32,
        pub magnifier_y: f32,
        pub magnifier_zoom: f32,
        pub cursor_visible: bool,
        pub cursor_x: f32,
        pub cursor_y: f32,
        pub cursor_hx: f32,
        pub cursor_hy: f32,
        pub cursor_w: f32,
        pub cursor_h: f32,
        pub has_mask: bool,
        pub tile_size: u32,
        pub mask_cols: u32,
        pub mask_rows: u32,
        pub cas_sharpness: f32,
    }

    pub(super) struct EglGlesState {
        display: EGLDisplay,
        config: EGLConfig,
        context: EGLContext,
        surface: EGLSurface,
        window: Option<NonNull<ANativeWindow>>,
        vao: GLuint,
        prog_planar: GLuint,
        prog_oes: GLuint,
        prog_oes_readback: GLuint,
        tex_plane0: GLuint,
        tex_plane1: GLuint,
        tex_plane2: GLuint,
        tex_lossless: GLuint,
        tex_mask: GLuint,
        tex_cursor: GLuint,
        tex_external_oes: GLuint,
        owns_external_oes: bool,
        fbo_readback: GLuint,
        tex_readback: GLuint,
        pbo_readback: GLuint,
        readback_w: u32,
        readback_h: u32,
        lossless_w: u32,
        lossless_h: u32,
        mask_w: u32,
        mask_h: u32,
        plane0_w: u32,
        plane0_h: u32,
        plane0_fmt: GLenum,
        oes_transform: [f32; 16],
        last_was_oes: bool,
        last_oes_tex_id: u32,
        last_planar_mode: u32,
        last_has_mask: bool,
        last_tile_size: u32,
        last_mask_cols: u32,
        last_mask_rows: u32,
        last_cas_sharpness: f32,
        last_src_w: u32,
        last_src_h: u32,
    }

    /// Scope-bound RAII guard binding `(display, surface, context)` on the calling thread and
    /// unconditionally releasing (`EGL_NO_SURFACE` / `EGL_NO_CONTEXT`) on every exit path so
    /// cross-thread UI/worker transitions never hit `EGL_BAD_ACCESS`.
    struct EglCurrentGuard {
        display: EGLDisplay,
    }

    impl EglCurrentGuard {
        fn make_current(
            display: EGLDisplay,
            surface: EGLSurface,
            context: EGLContext,
            err_msg: &str,
        ) -> HwResult<Self> {
            if display.is_null() || surface.is_null() || context.is_null() {
                return Err(HwError::Surface(err_msg.to_owned()));
            }
            // SAFETY: Valid non-null EGL handles exclusively owned by `&mut EglGlesState`.
            let ok = unsafe { eglMakeCurrent(display, surface, surface, context) };
            if ok == 0 {
                return Err(HwError::Surface(err_msg.to_owned()));
            }
            Ok(Self { display })
        }
    }

    impl Drop for EglCurrentGuard {
        fn drop(&mut self) {
            if !self.display.is_null() {
                // SAFETY: Unbind EGL context from the calling thread without locks or panics.
                unsafe {
                    let _ = eglMakeCurrent(
                        self.display,
                        EGL_NO_SURFACE,
                        EGL_NO_SURFACE,
                        EGL_NO_CONTEXT,
                    );
                }
            }
        }
    }

    // SAFETY: EGL/GLES3 context is exclusively owned and mutated through `&mut self`.
    unsafe impl Send for EglGlesState {}

    impl Drop for EglGlesState {
        fn drop(&mut self) {
            self.detach_sync_inner();
            // SAFETY: Clean up EGL context and display.
            unsafe {
                if !self.display.is_null() {
                    let _ = eglMakeCurrent(
                        self.display,
                        EGL_NO_SURFACE,
                        EGL_NO_SURFACE,
                        EGL_NO_CONTEXT,
                    );
                    if !self.context.is_null() {
                        let _ = eglDestroyContext(self.display, self.context);
                        self.context = EGL_NO_CONTEXT;
                    }
                    let _ = eglTerminate(self.display);
                    self.display = EGL_NO_DISPLAY;
                }
            }
        }
    }

    impl EglGlesState {
        pub(super) fn new() -> HwResult<Self> {
            // SAFETY: Initialize default EGL display and create a GLES 3.0 context.
            unsafe {
                let display = eglGetDisplay(EGL_DEFAULT_DISPLAY);
                if display.is_null() {
                    return Err(HwError::Surface(
                        "eglGetDisplay returned EGL_NO_DISPLAY".to_owned(),
                    ));
                }
                let mut major = 0;
                let mut minor = 0;
                if eglInitialize(display, &raw mut major, &raw mut minor) == 0 {
                    return Err(HwError::Surface("eglInitialize failed".to_owned()));
                }
                let cfg_attribs = [
                    EGL_RED_SIZE,
                    8,
                    EGL_GREEN_SIZE,
                    8,
                    EGL_BLUE_SIZE,
                    8,
                    EGL_ALPHA_SIZE,
                    8,
                    EGL_SURFACE_TYPE,
                    EGL_WINDOW_BIT,
                    EGL_RENDERABLE_TYPE,
                    EGL_OPENGL_ES3_BIT,
                    EGL_NONE,
                ];
                let mut config: EGLConfig = ptr::null_mut();
                let mut num_cfg: EGLint = 0;
                if eglChooseConfig(
                    display,
                    cfg_attribs.as_ptr(),
                    &raw mut config,
                    1,
                    &raw mut num_cfg,
                ) == 0
                    || num_cfg < 1
                    || config.is_null()
                {
                    let _ = eglTerminate(display);
                    return Err(HwError::Surface(
                        "eglChooseConfig for GLES3 failed".to_owned(),
                    ));
                }
                let ctx_attribs = [EGL_CONTEXT_CLIENT_VERSION, 3, EGL_NONE];
                let context =
                    eglCreateContext(display, config, EGL_NO_CONTEXT, ctx_attribs.as_ptr());
                if context.is_null() {
                    let _ = eglTerminate(display);
                    return Err(HwError::Surface(
                        "eglCreateContext(GLES3) failed".to_owned(),
                    ));
                }
                Ok(Self {
                    display,
                    config,
                    context,
                    surface: EGL_NO_SURFACE,
                    window: None,
                    vao: 0,
                    prog_planar: 0,
                    prog_oes: 0,
                    prog_oes_readback: 0,
                    tex_plane0: 0,
                    tex_plane1: 0,
                    tex_plane2: 0,
                    tex_lossless: 0,
                    tex_mask: 0,
                    tex_cursor: 0,
                    tex_external_oes: 0,
                    owns_external_oes: false,
                    fbo_readback: 0,
                    tex_readback: 0,
                    pbo_readback: 0,
                    readback_w: 0,
                    readback_h: 0,
                    lossless_w: 0,
                    lossless_h: 0,
                    mask_w: 0,
                    mask_h: 0,
                    plane0_w: 0,
                    plane0_h: 0,
                    plane0_fmt: 0,
                    oes_transform: [
                        1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0,
                        1.0,
                    ],
                    last_was_oes: false,
                    last_oes_tex_id: 0,
                    last_planar_mode: 0,
                    last_has_mask: false,
                    last_tile_size: 64,
                    last_mask_cols: 1,
                    last_mask_rows: 1,
                    last_cas_sharpness: 0.0,
                    last_src_w: 0,
                    last_src_h: 0,
                })
            }
        }

        fn ensure_gl_resources(&mut self) -> HwResult<()> {
            if self.prog_planar != 0 {
                return Ok(());
            }
            self.prog_planar = link_program(VERTEX_SHADER_SRC, FRAGMENT_PLANAR_SRC)?;
            // OES extension shader is best-effort (available on virtually all Android GLES3 GPUs).
            self.prog_oes = link_program(VERTEX_SHADER_SRC, FRAGMENT_OES_SRC).unwrap_or(0);
            self.prog_oes_readback =
                link_program(VERTEX_SHADER_SRC, FRAGMENT_OES_READBACK_SRC).unwrap_or(0);

            // SAFETY: Context is current; generate VAO and reusable 2D textures.
            unsafe {
                glGenVertexArrays(1, &raw mut self.vao);
                let mut texs = [0u32; 6];
                glGenTextures(6, texs.as_mut_ptr());
                self.tex_plane0 = texs[0];
                self.tex_plane1 = texs[1];
                self.tex_plane2 = texs[2];
                self.tex_lossless = texs[3];
                self.tex_mask = texs[4];
                self.tex_cursor = texs[5];

                for (i, &t) in texs.iter().enumerate() {
                    glBindTexture(GL_TEXTURE_2D, t);
                    let filter = if i == 4 { GL_NEAREST } else { GL_LINEAR };
                    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, filter);
                    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, filter);
                    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
                    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
                }
                // Initialize 1x1 dummy textures so unused samplers are always valid.
                let zero_px = [0u8; 4];
                for &t in &[
                    self.tex_plane0,
                    self.tex_plane1,
                    self.tex_plane2,
                    self.tex_lossless,
                    self.tex_cursor,
                ] {
                    glBindTexture(GL_TEXTURE_2D, t);
                    glTexImage2D(
                        GL_TEXTURE_2D,
                        0,
                        GL_RGBA8 as GLint,
                        1,
                        1,
                        0,
                        GL_RGBA,
                        GL_UNSIGNED_BYTE,
                        zero_px.as_ptr().cast(),
                    );
                }
                glBindTexture(GL_TEXTURE_2D, self.tex_mask);
                glTexImage2D(
                    GL_TEXTURE_2D,
                    0,
                    GL_R8UI as GLint,
                    1,
                    1,
                    0,
                    GL_RED_INTEGER,
                    GL_UNSIGNED_BYTE,
                    zero_px.as_ptr().cast(),
                );
            }
            Ok(())
        }

        fn destroy_gl_resources_while_current(&mut self) {
            // SAFETY: Context is current; delete all allocated GL resources safely.
            unsafe {
                if self.pbo_readback != 0 {
                    glDeleteBuffers(1, &raw const self.pbo_readback);
                    self.pbo_readback = 0;
                }
                if self.fbo_readback != 0 {
                    glDeleteFramebuffers(1, &raw const self.fbo_readback);
                    self.fbo_readback = 0;
                }
                if self.tex_readback != 0 {
                    glDeleteTextures(1, &raw const self.tex_readback);
                    self.tex_readback = 0;
                }
                let texs = [
                    self.tex_plane0,
                    self.tex_plane1,
                    self.tex_plane2,
                    self.tex_lossless,
                    self.tex_mask,
                    self.tex_cursor,
                ];
                glDeleteTextures(6, texs.as_ptr());
                self.tex_plane0 = 0;
                self.tex_plane1 = 0;
                self.tex_plane2 = 0;
                self.tex_lossless = 0;
                self.tex_mask = 0;
                self.tex_cursor = 0;
                if self.owns_external_oes && self.tex_external_oes != 0 {
                    glDeleteTextures(1, &raw const self.tex_external_oes);
                    self.tex_external_oes = 0;
                    self.owns_external_oes = false;
                }
                if self.vao != 0 {
                    glDeleteVertexArrays(1, &raw const self.vao);
                    self.vao = 0;
                }
                if self.prog_planar != 0 {
                    glDeleteProgram(self.prog_planar);
                    self.prog_planar = 0;
                }
                if self.prog_oes != 0 {
                    glDeleteProgram(self.prog_oes);
                    self.prog_oes = 0;
                }
                if self.prog_oes_readback != 0 {
                    glDeleteProgram(self.prog_oes_readback);
                    self.prog_oes_readback = 0;
                }
                self.lossless_w = 0;
                self.lossless_h = 0;
                self.mask_w = 0;
                self.mask_h = 0;
                self.plane0_w = 0;
                self.plane0_h = 0;
                self.plane0_fmt = 0;
                self.readback_w = 0;
                self.readback_h = 0;
                self.last_was_oes = false;
                self.last_oes_tex_id = 0;
                self.last_planar_mode = 0;
                self.last_has_mask = false;
                self.last_tile_size = 64;
                self.last_mask_cols = 1;
                self.last_mask_rows = 1;
                self.last_cas_sharpness = 0.0;
                self.last_src_w = 0;
                self.last_src_h = 0;
            }
        }

        pub(super) fn attach_window(
            &mut self,
            window_ptr: usize,
            external_tex_id: u32,
        ) -> HwResult<(u32, u32)> {
            self.detach_sync_inner();
            let raw_win = window_ptr as *mut ANativeWindow;
            let Some(win) = NonNull::new(raw_win) else {
                return Err(HwError::InvalidInput(
                    "null ANativeWindow pointer".to_owned(),
                ));
            };
            // SAFETY: Acquire ANativeWindow reference before creating EGLSurface.
            let surface = unsafe {
                ANativeWindow_acquire(win.as_ptr());
                let surface = eglCreateWindowSurface(
                    self.display,
                    self.config,
                    win.as_ptr().cast(),
                    ptr::null(),
                );
                if surface.is_null() {
                    ANativeWindow_release(win.as_ptr());
                    return Err(HwError::Surface("eglCreateWindowSurface failed".to_owned()));
                }
                surface
            };

            let egl_guard = match EglCurrentGuard::make_current(
                self.display,
                surface,
                self.context,
                "eglMakeCurrent failed on attach",
            ) {
                Ok(guard) => guard,
                Err(err) => {
                    // SAFETY: Surface was created above and never became current.
                    unsafe {
                        let _ = eglDestroySurface(self.display, surface);
                        ANativeWindow_release(win.as_ptr());
                    }
                    return Err(err);
                }
            };
            self.surface = surface;
            self.window = Some(win);

            if let Err(err) = self.ensure_gl_resources() {
                drop(egl_guard);
                self.detach_sync_inner();
                return Err(err);
            }
            if external_tex_id != 0 {
                self.tex_external_oes = external_tex_id;
                self.owns_external_oes = false;
            } else if self.tex_external_oes == 0 {
                let mut oes_id = 0u32;
                // SAFETY: Context is current; allocate an external OES texture name for SurfaceTexture.
                unsafe {
                    glGenTextures(1, &raw mut oes_id);
                    glBindTexture(GL_TEXTURE_EXTERNAL_OES, oes_id);
                    glTexParameteri(GL_TEXTURE_EXTERNAL_OES, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
                    glTexParameteri(GL_TEXTURE_EXTERNAL_OES, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
                    glTexParameteri(GL_TEXTURE_EXTERNAL_OES, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
                    glTexParameteri(GL_TEXTURE_EXTERNAL_OES, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
                }
                self.tex_external_oes = oes_id;
                self.owns_external_oes = true;
            }

            let mut w = 0i32;
            let mut h = 0i32;
            // SAFETY: Query actual EGL surface dimensions while surface is valid.
            unsafe {
                let _ = eglQuerySurface(self.display, self.surface, EGL_WIDTH, &raw mut w);
                let _ = eglQuerySurface(self.display, self.surface, EGL_HEIGHT, &raw mut h);
            }
            // `egl_guard` drops here, unbinding EGLContext from the UI thread so the receiver
            // worker thread can bind without hitting `EGL_BAD_ACCESS`.
            drop(egl_guard);
            Ok((w.max(1) as u32, h.max(1) as u32))
        }

        pub(super) fn external_oes_texture_id(&self) -> u32 {
            self.tex_external_oes
        }

        pub(super) fn set_external_oes_texture_id(&mut self, tex_id: u32) {
            self.tex_external_oes = tex_id;
            self.owns_external_oes = false;
        }

        pub(super) fn set_oes_transform(&mut self, mat: [f32; 16]) {
            self.oes_transform = mat;
        }

        pub(super) fn upload_cursor(&mut self, rgba: &[u8], w: u32, h: u32) -> HwResult<()> {
            if self.surface.is_null() || self.tex_cursor == 0 {
                return Ok(());
            }
            let _egl_guard = EglCurrentGuard::make_current(
                self.display,
                self.surface,
                self.context,
                "eglMakeCurrent failed for cursor upload",
            )?;
            // SAFETY: Context is current for the scope of `_egl_guard`.
            unsafe {
                glBindTexture(GL_TEXTURE_2D, self.tex_cursor);
                glPixelStorei(GL_UNPACK_ALIGNMENT, 4);
                glPixelStorei(GL_UNPACK_ROW_LENGTH, 0);
                glTexImage2D(
                    GL_TEXTURE_2D,
                    0,
                    GL_RGBA8 as GLint,
                    w as GLsizei,
                    h as GLsizei,
                    0,
                    GL_RGBA,
                    GL_UNSIGNED_BYTE,
                    rgba.as_ptr().cast(),
                );
            }
            Ok(())
        }

        fn upload_rgba_texture_rects(
            tex: GLuint,
            slot_w: &mut u32,
            slot_h: &mut u32,
            rgba: &[u8],
            w: u32,
            h: u32,
            dirty_rects: &[DirtyRect],
        ) {
            let reallocated = *slot_w != w || *slot_h != h;
            // SAFETY: Context is current; `rgba` has been bounds-checked to `>= w * h * 4`.
            unsafe {
                glBindTexture(GL_TEXTURE_2D, tex);
                glPixelStorei(GL_UNPACK_ALIGNMENT, 4);
                if reallocated || dirty_rects.is_empty() {
                    glPixelStorei(GL_UNPACK_ROW_LENGTH, 0);
                    glTexImage2D(
                        GL_TEXTURE_2D,
                        0,
                        GL_RGBA8 as GLint,
                        w as GLsizei,
                        h as GLsizei,
                        0,
                        GL_RGBA,
                        GL_UNSIGNED_BYTE,
                        rgba.as_ptr().cast(),
                    );
                    *slot_w = w;
                    *slot_h = h;
                } else {
                    glPixelStorei(GL_UNPACK_ROW_LENGTH, w as GLint);
                    let row_bytes = (w as usize) * 4;
                    for r in dirty_rects {
                        let Some(c) = r.clamp_to(w, h) else { continue };
                        let off = (c.y as usize) * row_bytes + (c.x as usize) * 4;
                        glTexSubImage2D(
                            GL_TEXTURE_2D,
                            0,
                            c.x as GLint,
                            c.y as GLint,
                            c.width as GLsizei,
                            c.height as GLsizei,
                            GL_RGBA,
                            GL_UNSIGNED_BYTE,
                            rgba.as_ptr().add(off).cast(),
                        );
                    }
                    glPixelStorei(GL_UNPACK_ROW_LENGTH, 0);
                }
            }
        }

        fn upload_mask(&mut self, mask: &[u8], cols: u32, rows: u32) {
            // SAFETY: Context is current; `mask` validated >= `cols * rows`.
            unsafe {
                glBindTexture(GL_TEXTURE_2D, self.tex_mask);
                glPixelStorei(GL_UNPACK_ALIGNMENT, 1);
                glPixelStorei(GL_UNPACK_ROW_LENGTH, 0);
                if self.mask_w != cols || self.mask_h != rows {
                    glTexImage2D(
                        GL_TEXTURE_2D,
                        0,
                        GL_R8UI as GLint,
                        cols as GLsizei,
                        rows as GLsizei,
                        0,
                        GL_RED_INTEGER,
                        GL_UNSIGNED_BYTE,
                        mask.as_ptr().cast(),
                    );
                    self.mask_w = cols;
                    self.mask_h = rows;
                } else {
                    glTexSubImage2D(
                        GL_TEXTURE_2D,
                        0,
                        0,
                        0,
                        cols as GLsizei,
                        rows as GLsizei,
                        GL_RED_INTEGER,
                        GL_UNSIGNED_BYTE,
                        mask.as_ptr().cast(),
                    );
                }
            }
        }

        fn bind_common_uniforms(prog: GLuint, params: &DrawParams) {
            // SAFETY: `prog` is active via `glUseProgram(prog)`.
            unsafe {
                glUniform1ui(
                    glGetUniformLocation(prog, c"uHasMask".as_ptr()),
                    u32::from(params.has_mask),
                );
                glUniform1ui(
                    glGetUniformLocation(prog, c"uTileSize".as_ptr()),
                    params.tile_size.max(1),
                );
                glUniform1ui(
                    glGetUniformLocation(prog, c"uMaskCols".as_ptr()),
                    params.mask_cols.max(1),
                );
                glUniform1ui(
                    glGetUniformLocation(prog, c"uMaskRows".as_ptr()),
                    params.mask_rows.max(1),
                );
                glUniform1f(
                    glGetUniformLocation(prog, c"uCasSharpness".as_ptr()),
                    params.cas_sharpness,
                );
                glUniform4f(
                    glGetUniformLocation(prog, c"uViewportProj".as_ptr()),
                    params.u_scale,
                    params.v_scale,
                    params.u_offset,
                    params.v_offset,
                );
                glUniform2f(
                    glGetUniformLocation(prog, c"uSrcSize".as_ptr()),
                    params.src_w.max(1) as f32,
                    params.src_h.max(1) as f32,
                );
                glUniform2f(
                    glGetUniformLocation(prog, c"uDstSize".as_ptr()),
                    params.dst_w.max(1) as f32,
                    params.dst_h.max(1) as f32,
                );
                glUniform1ui(
                    glGetUniformLocation(prog, c"uMagnifierActive".as_ptr()),
                    u32::from(params.magnifier_active),
                );
                glUniform3f(
                    glGetUniformLocation(prog, c"uMagnifier".as_ptr()),
                    params.magnifier_x,
                    params.magnifier_y,
                    params.magnifier_zoom,
                );
                glUniform1ui(
                    glGetUniformLocation(prog, c"uCursorVisible".as_ptr()),
                    u32::from(params.cursor_visible),
                );
                glUniform4f(
                    glGetUniformLocation(prog, c"uCursorPosHot".as_ptr()),
                    params.cursor_x,
                    params.cursor_y,
                    params.cursor_hx,
                    params.cursor_hy,
                );
                glUniform2f(
                    glGetUniformLocation(prog, c"uCursorSize".as_ptr()),
                    params.cursor_w,
                    params.cursor_h,
                );
                glUniform3f(
                    glGetUniformLocation(prog, c"uBackdrop".as_ptr()),
                    0x0F as f32 / 255.0,
                    0x13 as f32 / 255.0,
                    0x1C as f32 / 255.0,
                );
            }
        }

        fn draw_external_oes_pass_while_current(&self, effective_oes: u32, params: &DrawParams) {
            // SAFETY: Caller holds an active `EglCurrentGuard` and `prog_oes != 0`.
            unsafe {
                glBindFramebuffer(GL_FRAMEBUFFER, 0);
                glViewport(0, 0, params.dst_w as GLsizei, params.dst_h as GLsizei);
                glClearColor(
                    0x0F as f32 / 255.0,
                    0x13 as f32 / 255.0,
                    0x1C as f32 / 255.0,
                    1.0,
                );
                glClear(GL_COLOR_BUFFER_BIT);

                glUseProgram(self.prog_oes);
                glActiveTexture(GL_TEXTURE0);
                glBindTexture(GL_TEXTURE_EXTERNAL_OES, effective_oes);
                glUniform1i(
                    glGetUniformLocation(self.prog_oes, c"uVideoOes".as_ptr()),
                    0,
                );
                glUniformMatrix4fv(
                    glGetUniformLocation(self.prog_oes, c"uOesTransform".as_ptr()),
                    1,
                    0,
                    self.oes_transform.as_ptr(),
                );
                glActiveTexture(GL_TEXTURE0 + 1);
                glBindTexture(GL_TEXTURE_2D, self.tex_lossless);
                glUniform1i(
                    glGetUniformLocation(self.prog_oes, c"uLosslessTex".as_ptr()),
                    1,
                );
                glActiveTexture(GL_TEXTURE0 + 2);
                glBindTexture(GL_TEXTURE_2D, self.tex_mask);
                glUniform1i(glGetUniformLocation(self.prog_oes, c"uMaskTex".as_ptr()), 2);
                glActiveTexture(GL_TEXTURE0 + 3);
                glBindTexture(GL_TEXTURE_2D, self.tex_cursor);
                glUniform1i(
                    glGetUniformLocation(self.prog_oes, c"uCursorTex".as_ptr()),
                    3,
                );

                Self::bind_common_uniforms(self.prog_oes, params);
                glBindVertexArray(self.vao);
                glDrawArrays(GL_TRIANGLES, 0, 3);
                let _ = eglSwapBuffers(self.display, self.surface);
            }
        }

        fn draw_planar_pass_while_current(&self, mode: u32, params: &DrawParams) {
            // SAFETY: Caller holds an active `EglCurrentGuard` and `prog_planar != 0`.
            unsafe {
                glBindFramebuffer(GL_FRAMEBUFFER, 0);
                glViewport(0, 0, params.dst_w as GLsizei, params.dst_h as GLsizei);
                glClearColor(
                    0x0F as f32 / 255.0,
                    0x13 as f32 / 255.0,
                    0x1C as f32 / 255.0,
                    1.0,
                );
                glClear(GL_COLOR_BUFFER_BIT);

                glUseProgram(self.prog_planar);
                glUniform1ui(
                    glGetUniformLocation(self.prog_planar, c"uMode".as_ptr()),
                    mode,
                );
                glActiveTexture(GL_TEXTURE0);
                glBindTexture(GL_TEXTURE_2D, self.tex_plane0);
                glUniform1i(
                    glGetUniformLocation(self.prog_planar, c"uPlane0".as_ptr()),
                    0,
                );
                glActiveTexture(GL_TEXTURE0 + 1);
                glBindTexture(GL_TEXTURE_2D, self.tex_plane1);
                glUniform1i(
                    glGetUniformLocation(self.prog_planar, c"uPlane1".as_ptr()),
                    1,
                );
                glActiveTexture(GL_TEXTURE0 + 2);
                glBindTexture(GL_TEXTURE_2D, self.tex_plane2);
                glUniform1i(
                    glGetUniformLocation(self.prog_planar, c"uPlane2".as_ptr()),
                    2,
                );
                glActiveTexture(GL_TEXTURE0 + 3);
                glBindTexture(GL_TEXTURE_2D, self.tex_lossless);
                glUniform1i(
                    glGetUniformLocation(self.prog_planar, c"uLosslessTex".as_ptr()),
                    3,
                );
                glActiveTexture(GL_TEXTURE0 + 4);
                glBindTexture(GL_TEXTURE_2D, self.tex_mask);
                glUniform1i(
                    glGetUniformLocation(self.prog_planar, c"uMaskTex".as_ptr()),
                    4,
                );
                glActiveTexture(GL_TEXTURE0 + 5);
                glBindTexture(GL_TEXTURE_2D, self.tex_cursor);
                glUniform1i(
                    glGetUniformLocation(self.prog_planar, c"uCursorTex".as_ptr()),
                    5,
                );

                Self::bind_common_uniforms(self.prog_planar, params);
                glBindVertexArray(self.vao);
                glDrawArrays(GL_TRIANGLES, 0, 3);
                let _ = eglSwapBuffers(self.display, self.surface);
            }
        }

        pub(super) fn draw_external_oes(
            &mut self,
            tex_id: u32,
            lossless_rgba: Option<&[u8]>,
            dirty_rects: &[DirtyRect],
            mask: Option<(&[u8], u32, u32)>,
            params: &DrawParams,
        ) -> HwResult<()> {
            if self.surface.is_null() || self.prog_oes == 0 {
                return Err(HwError::Surface(
                    "Android GLES3 OES presenter unavailable".to_owned(),
                ));
            }
            let effective_oes = if tex_id != 0 {
                tex_id
            } else {
                self.tex_external_oes
            };
            if effective_oes == 0 {
                return Err(HwError::Surface(
                    "no GL_TEXTURE_EXTERNAL_OES texture bound".to_owned(),
                ));
            }
            let _egl_guard = EglCurrentGuard::make_current(
                self.display,
                self.surface,
                self.context,
                "eglMakeCurrent failed",
            )?;
            if let (Some(l_rgba), Some((m_bytes, mc, mr))) = (lossless_rgba, mask) {
                Self::upload_rgba_texture_rects(
                    self.tex_lossless,
                    &mut self.lossless_w,
                    &mut self.lossless_h,
                    l_rgba,
                    params.src_w,
                    params.src_h,
                    dirty_rects,
                );
                self.upload_mask(m_bytes, mc, mr);
            }
            self.draw_external_oes_pass_while_current(effective_oes, params);
            self.last_was_oes = true;
            self.last_oes_tex_id = effective_oes;
            self.last_has_mask = params.has_mask;
            self.last_tile_size = params.tile_size;
            self.last_mask_cols = params.mask_cols;
            self.last_mask_rows = params.mask_rows;
            self.last_cas_sharpness = params.cas_sharpness;
            self.last_src_w = params.src_w;
            self.last_src_h = params.src_h;
            Ok(())
        }

        #[allow(clippy::too_many_arguments)]
        pub(super) fn draw_planar(
            &mut self,
            mode: u32,
            plane0: &[u8],
            plane1: Option<&[u8]>,
            plane2: Option<&[u8]>,
            stride_px: u32,
            lossless_rgba: Option<&[u8]>,
            dirty_rects: &[DirtyRect],
            mask: Option<(&[u8], u32, u32)>,
            params: &DrawParams,
        ) -> HwResult<()> {
            if self.surface.is_null() || self.prog_planar == 0 {
                return Err(HwError::Surface(
                    "Android GLES3 planar presenter unavailable".to_owned(),
                ));
            }
            let _egl_guard = EglCurrentGuard::make_current(
                self.display,
                self.surface,
                self.context,
                "eglMakeCurrent failed",
            )?;
            // SAFETY: Context is current for the scope of `_egl_guard`.
            unsafe {
                if mode == 0 {
                    // Switching from NV12/I420 (`GL_R8`) back to lossless desktop (`GL_RGBA8`)
                    // must reallocate `tex_plane0` with `glTexImage2D` even if `dirty_rects` is set.
                    if self.plane0_fmt != GL_RGBA8 {
                        self.plane0_w = 0;
                        self.plane0_h = 0;
                    }
                    Self::upload_rgba_texture_rects(
                        self.tex_plane0,
                        &mut self.plane0_w,
                        &mut self.plane0_h,
                        plane0,
                        params.src_w,
                        params.src_h,
                        dirty_rects,
                    );
                    self.plane0_fmt = GL_RGBA8;
                } else {
                    glPixelStorei(GL_UNPACK_ALIGNMENT, 1);
                    glPixelStorei(GL_UNPACK_ROW_LENGTH, stride_px as GLint);
                    glBindTexture(GL_TEXTURE_2D, self.tex_plane0);
                    glTexImage2D(
                        GL_TEXTURE_2D,
                        0,
                        GL_R8 as GLint,
                        params.src_w as GLsizei,
                        params.src_h as GLsizei,
                        0,
                        GL_RED,
                        GL_UNSIGNED_BYTE,
                        plane0.as_ptr().cast(),
                    );
                    self.plane0_w = params.src_w;
                    self.plane0_h = params.src_h;
                    self.plane0_fmt = GL_R8;

                    let cw = params.src_w.div_ceil(2);
                    let ch = params.src_h.div_ceil(2);
                    if mode == 1 {
                        if let Some(uv) = plane1 {
                            glPixelStorei(GL_UNPACK_ROW_LENGTH, (stride_px / 2) as GLint);
                            glBindTexture(GL_TEXTURE_2D, self.tex_plane1);
                            glTexImage2D(
                                GL_TEXTURE_2D,
                                0,
                                GL_RG8 as GLint,
                                cw as GLsizei,
                                ch as GLsizei,
                                0,
                                GL_RG,
                                GL_UNSIGNED_BYTE,
                                uv.as_ptr().cast(),
                            );
                        }
                    } else if let (Some(u), Some(v)) = (plane1, plane2) {
                        glPixelStorei(GL_UNPACK_ROW_LENGTH, (stride_px.div_ceil(2)) as GLint);
                        glBindTexture(GL_TEXTURE_2D, self.tex_plane1);
                        glTexImage2D(
                            GL_TEXTURE_2D,
                            0,
                            GL_R8 as GLint,
                            cw as GLsizei,
                            ch as GLsizei,
                            0,
                            GL_RED,
                            GL_UNSIGNED_BYTE,
                            u.as_ptr().cast(),
                        );
                        glBindTexture(GL_TEXTURE_2D, self.tex_plane2);
                        glTexImage2D(
                            GL_TEXTURE_2D,
                            0,
                            GL_R8 as GLint,
                            cw as GLsizei,
                            ch as GLsizei,
                            0,
                            GL_RED,
                            GL_UNSIGNED_BYTE,
                            v.as_ptr().cast(),
                        );
                    }
                    glPixelStorei(GL_UNPACK_ROW_LENGTH, 0);
                }

                if let (Some(l_rgba), Some((m_bytes, mc, mr))) = (lossless_rgba, mask) {
                    Self::upload_rgba_texture_rects(
                        self.tex_lossless,
                        &mut self.lossless_w,
                        &mut self.lossless_h,
                        l_rgba,
                        params.src_w,
                        params.src_h,
                        dirty_rects,
                    );
                    self.upload_mask(m_bytes, mc, mr);
                }
            }
            self.draw_planar_pass_while_current(mode, params);
            self.last_was_oes = false;
            self.last_planar_mode = mode;
            self.last_has_mask = params.has_mask;
            self.last_tile_size = params.tile_size;
            self.last_mask_cols = params.mask_cols;
            self.last_mask_rows = params.mask_rows;
            self.last_cas_sharpness = params.cas_sharpness;
            self.last_src_w = params.src_w;
            self.last_src_h = params.src_h;
            Ok(())
        }

        /// Re-presents the GPU-resident last frame with updated viewport/loupe/cursor/drawable
        /// uniforms and zero pixel upload (keeps static 0 B/f desktop interactive at 120 Hz).
        pub(super) fn re_present_cached_frame(&mut self, params: &DrawParams) -> HwResult<()> {
            if self.surface.is_null() || self.last_src_w == 0 || self.last_src_h == 0 {
                return Ok(());
            }
            let _egl_guard = EglCurrentGuard::make_current(
                self.display,
                self.surface,
                self.context,
                "eglMakeCurrent failed for cached re-present",
            )?;
            let effective = DrawParams {
                has_mask: self.last_has_mask,
                tile_size: self.last_tile_size,
                mask_cols: self.last_mask_cols,
                mask_rows: self.last_mask_rows,
                cas_sharpness: self.last_cas_sharpness,
                ..*params
            };
            if self.last_was_oes {
                if self.prog_oes != 0 && self.last_oes_tex_id != 0 {
                    self.draw_external_oes_pass_while_current(self.last_oes_tex_id, &effective);
                }
            } else if self.prog_planar != 0 {
                self.draw_planar_pass_while_current(self.last_planar_mode, &effective);
            }
            Ok(())
        }

        /// On-demand single-frame offscreen FBO + PBO (`GL_PIXEL_PACK_BUFFER`) BGRA8 readback
        /// during motion -> still transitions to seed `UspReceiver`'s CPU `Compositor` base.
        pub(super) fn read_last_frame_fbo_pbo_bgra(
            &mut self,
            dst: &mut [u8],
        ) -> HwResult<(u32, u32)> {
            if self.surface.is_null() || self.last_src_w == 0 || self.last_src_h == 0 {
                return Err(HwError::Surface(
                    "no frame available for FBO+PBO readback".to_owned(),
                ));
            }
            let w = self.last_src_w;
            let h = self.last_src_h;
            let needed = crate::types::PixelFormat::bgra_byte_len(w, h)?;
            if dst.len() < needed {
                return Err(HwError::InvalidInput(format!(
                    "FBO+PBO readback buffer too small: need {needed}, got {}",
                    dst.len()
                )));
            }
            let _egl_guard = EglCurrentGuard::make_current(
                self.display,
                self.surface,
                self.context,
                "eglMakeCurrent failed for FBO readback",
            )?;
            // SAFETY: Context is current for the scope of `_egl_guard`; renders last frame 1:1 into offscreen FBO and reads via PBO.
            unsafe {
                if self.fbo_readback == 0 {
                    glGenFramebuffers(1, &raw mut self.fbo_readback);
                    glGenTextures(1, &raw mut self.tex_readback);
                    glGenBuffers(1, &raw mut self.pbo_readback);
                }
                if self.readback_w != w || self.readback_h != h {
                    glBindTexture(GL_TEXTURE_2D, self.tex_readback);
                    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
                    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
                    glTexImage2D(
                        GL_TEXTURE_2D,
                        0,
                        GL_RGBA8 as GLint,
                        w as GLsizei,
                        h as GLsizei,
                        0,
                        GL_RGBA,
                        GL_UNSIGNED_BYTE,
                        ptr::null(),
                    );
                    glBindFramebuffer(GL_FRAMEBUFFER, self.fbo_readback);
                    glFramebufferTexture2D(
                        GL_FRAMEBUFFER,
                        GL_COLOR_ATTACHMENT0,
                        GL_TEXTURE_2D,
                        self.tex_readback,
                        0,
                    );
                    glBindBuffer(GL_PIXEL_PACK_BUFFER, self.pbo_readback);
                    glBufferData(
                        GL_PIXEL_PACK_BUFFER,
                        needed as GLsizeiptr,
                        ptr::null(),
                        GL_STREAM_READ,
                    );
                    glBindBuffer(GL_PIXEL_PACK_BUFFER, 0);
                    self.readback_w = w;
                    self.readback_h = h;
                } else {
                    glBindFramebuffer(GL_FRAMEBUFFER, self.fbo_readback);
                }

                if glCheckFramebufferStatus(GL_FRAMEBUFFER) != GL_FRAMEBUFFER_COMPLETE {
                    glBindFramebuffer(GL_FRAMEBUFFER, 0);
                    return Err(HwError::Surface(
                        "offscreen readback FBO incomplete".to_owned(),
                    ));
                }

                glViewport(0, 0, w as GLsizei, h as GLsizei);
                if self.last_was_oes && self.prog_oes_readback != 0 && self.tex_external_oes != 0 {
                    glUseProgram(self.prog_oes_readback);
                    glActiveTexture(GL_TEXTURE0);
                    glBindTexture(GL_TEXTURE_EXTERNAL_OES, self.tex_external_oes);
                    glUniform1i(
                        glGetUniformLocation(self.prog_oes_readback, c"uVideoOes".as_ptr()),
                        0,
                    );
                    glUniformMatrix4fv(
                        glGetUniformLocation(self.prog_oes_readback, c"uOesTransform".as_ptr()),
                        1,
                        0,
                        self.oes_transform.as_ptr(),
                    );
                } else {
                    let identity = DrawParams {
                        u_scale: 1.0,
                        v_scale: 1.0,
                        u_offset: 0.0,
                        v_offset: 0.0,
                        src_w: w,
                        src_h: h,
                        dst_w: w,
                        dst_h: h,
                        magnifier_active: false,
                        magnifier_x: 0.5,
                        magnifier_y: 0.5,
                        magnifier_zoom: 2.2,
                        cursor_visible: false,
                        cursor_x: 0.0,
                        cursor_y: 0.0,
                        cursor_hx: 0.0,
                        cursor_hy: 0.0,
                        cursor_w: 0.0,
                        cursor_h: 0.0,
                        has_mask: false,
                        tile_size: 64,
                        mask_cols: 1,
                        mask_rows: 1,
                        cas_sharpness: 0.0,
                    };
                    glUseProgram(self.prog_planar);
                    glUniform1ui(
                        glGetUniformLocation(self.prog_planar, c"uMode".as_ptr()),
                        if self.plane0_fmt == GL_RGBA8 {
                            0
                        } else {
                            self.last_planar_mode.max(1)
                        },
                    );
                    glActiveTexture(GL_TEXTURE0);
                    glBindTexture(GL_TEXTURE_2D, self.tex_plane0);
                    glUniform1i(
                        glGetUniformLocation(self.prog_planar, c"uPlane0".as_ptr()),
                        0,
                    );
                    glActiveTexture(GL_TEXTURE0 + 1);
                    glBindTexture(GL_TEXTURE_2D, self.tex_plane1);
                    glUniform1i(
                        glGetUniformLocation(self.prog_planar, c"uPlane1".as_ptr()),
                        1,
                    );
                    glActiveTexture(GL_TEXTURE0 + 2);
                    glBindTexture(GL_TEXTURE_2D, self.tex_plane2);
                    glUniform1i(
                        glGetUniformLocation(self.prog_planar, c"uPlane2".as_ptr()),
                        2,
                    );
                    Self::bind_common_uniforms(self.prog_planar, &identity);
                }
                glBindVertexArray(self.vao);
                glDrawArrays(GL_TRIANGLES, 0, 3);

                glPixelStorei(GL_PACK_ALIGNMENT, 4);
                glBindBuffer(GL_PIXEL_PACK_BUFFER, self.pbo_readback);
                glReadPixels(
                    0,
                    0,
                    w as GLsizei,
                    h as GLsizei,
                    GL_RGBA,
                    GL_UNSIGNED_BYTE,
                    ptr::null_mut(),
                );
                let mapped = glMapBufferRange(
                    GL_PIXEL_PACK_BUFFER,
                    0,
                    needed as GLsizeiptr,
                    GL_MAP_READ_BIT,
                );
                if mapped.is_null() {
                    glBindBuffer(GL_PIXEL_PACK_BUFFER, 0);
                    glBindFramebuffer(GL_FRAMEBUFFER, 0);
                    return Err(HwError::Surface(
                        "glMapBufferRange returned null for PBO readback".to_owned(),
                    ));
                }
                let src_rgba = std::slice::from_raw_parts(mapped.cast::<u8>(), needed);
                // Flip vertically from GLES bottom-left readback origin into top-left BGRA8.
                let row_bytes = (w as usize) * 4;
                for y in 0..(h as usize) {
                    let src_row =
                        &src_rgba[(h as usize - 1 - y) * row_bytes..(h as usize - y) * row_bytes];
                    let dst_row = &mut dst[y * row_bytes..(y + 1) * row_bytes];
                    let (src_px, _) = src_row.as_chunks::<4>();
                    let (dst_px, _) = dst_row.as_chunks_mut::<4>();
                    for (d, s) in dst_px.iter_mut().zip(src_px.iter()) {
                        *d = [s[2], s[1], s[0], 0xFF];
                    }
                }
                let _ = glUnmapBuffer(GL_PIXEL_PACK_BUFFER);
                glBindBuffer(GL_PIXEL_PACK_BUFFER, 0);
                glBindFramebuffer(GL_FRAMEBUFFER, 0);
            }
            Ok((w, h))
        }

        /// Synchronously finishes GPU work, detaches `EGLSurface`, destroys `EGLSurface`, and releases
        /// `ANativeWindow` so `surfaceDestroyed` never encounters `BufferQueue abandoned`.
        pub(super) fn detach_sync_inner(&mut self) {
            // SAFETY: Synchronous EGL teardown ordering.
            unsafe {
                if !self.display.is_null() && !self.surface.is_null() {
                    if eglMakeCurrent(self.display, self.surface, self.surface, self.context) != 0 {
                        glFinish();
                        self.destroy_gl_resources_while_current();
                    }
                    let _ = eglMakeCurrent(
                        self.display,
                        EGL_NO_SURFACE,
                        EGL_NO_SURFACE,
                        EGL_NO_CONTEXT,
                    );
                    let _ = eglDestroySurface(self.display, self.surface);
                    self.surface = EGL_NO_SURFACE;
                }
                if let Some(win) = self.window.take() {
                    ANativeWindow_release(win.as_ptr());
                }
            }
        }
    }
}

/// Android EGL/GLES3 single-pass `HybridAdaptive` presenter implementing [`MobileSurfacePresenter`].
pub struct AndroidGlesPresenter {
    egl: ffi::EglGlesState,
    attached: AtomicBool,
    drawable_w: u32,
    drawable_h: u32,
    scale: f32,
    last_src_w: u32,
    last_src_h: u32,
    transform: ViewportTransform,
    cursor: CursorUploadCache,
    scratch_rgba: Vec<u8>,
}

impl fmt::Debug for AndroidGlesPresenter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AndroidGlesPresenter")
            .field("attached", &self.attached.load(Ordering::Relaxed))
            .field("drawable_w", &self.drawable_w)
            .field("drawable_h", &self.drawable_h)
            .field("scale", &self.scale)
            .field("transform", &self.transform)
            .finish_non_exhaustive()
    }
}

impl AndroidGlesPresenter {
    /// Creates a detached Android EGL/GLES3 presenter. Call [`MobileSurfacePresenter::attach_surface`]
    /// with an `ANativeWindow` handle before presenting frames.
    pub fn new() -> HwResult<Self> {
        Ok(Self {
            egl: ffi::EglGlesState::new()?,
            attached: AtomicBool::new(false),
            drawable_w: 0,
            drawable_h: 0,
            scale: 1.0,
            last_src_w: 0,
            last_src_h: 0,
            transform: ViewportTransform::default(),
            cursor: CursorUploadCache::new(),
            scratch_rgba: Vec::new(),
        })
    }

    /// Returns the OpenGL ES `GL_TEXTURE_EXTERNAL_OES` texture name bound for Android `SurfaceTexture`.
    pub fn external_oes_texture_id(&self) -> u32 {
        self.egl.external_oes_texture_id()
    }

    /// Binds a caller-created `GL_TEXTURE_EXTERNAL_OES` texture ID (from JNI `SurfaceTexture`).
    pub fn attach_external_oes_texture(&mut self, tex_id: u32) {
        self.egl.set_external_oes_texture_id(tex_id);
    }

    /// Updates the 4x4 column-major texture transform matrix returned by
    /// `SurfaceTexture.getTransformMatrix(float[16])`.
    pub fn set_oes_transform_matrix(&mut self, matrix_4x4: [f32; 16]) {
        self.egl.set_oes_transform(matrix_4x4);
    }

    #[allow(clippy::too_many_arguments)]
    fn build_draw_params(
        &self,
        src_w: u32,
        src_h: u32,
        has_mask: bool,
        tile_size: u32,
        mask_cols: u32,
        mask_rows: u32,
        cas_sharpness: f32,
    ) -> ffi::DrawParams {
        let proj = self.transform.compute_projection(
            src_w,
            src_h,
            self.drawable_w.max(1),
            self.drawable_h.max(1),
        );
        let (cx, cy) = self.cursor.position();
        let (hx, hy) = self.cursor.hotspot();
        let (cw, ch) = self.cursor.dimensions();
        ffi::DrawParams {
            u_scale: proj.u_scale,
            v_scale: proj.v_scale,
            u_offset: proj.u_offset,
            v_offset: proj.v_offset,
            src_w,
            src_h,
            dst_w: self.drawable_w.max(1),
            dst_h: self.drawable_h.max(1),
            magnifier_active: self.transform.magnifier_active,
            magnifier_x: self.transform.magnifier_x,
            magnifier_y: self.transform.magnifier_y,
            magnifier_zoom: self.transform.magnifier_zoom,
            cursor_visible: self.cursor.visible(),
            cursor_x: cx,
            cursor_y: cy,
            cursor_hx: hx as f32,
            cursor_hy: hy as f32,
            cursor_w: cw as f32,
            cursor_h: ch as f32,
            has_mask,
            tile_size,
            mask_cols,
            mask_rows,
            cas_sharpness,
        }
    }
    fn re_present_cached_frame(&mut self) {
        if !self.attached.load(Ordering::Acquire) || self.last_src_w == 0 || self.last_src_h == 0 {
            return;
        }
        let params = self.build_draw_params(self.last_src_w, self.last_src_h, false, 64, 1, 1, 0.0);
        let _ = self.egl.re_present_cached_frame(&params);
    }
}

impl MobileSurfacePresenter for AndroidGlesPresenter {
    fn backend_name(&self) -> &'static str {
        "Android ANativeWindow + EGL/GLES3"
    }

    fn attach_surface(
        &mut self,
        surface: MobileNativeSurface,
        width: u32,
        height: u32,
        scale: f32,
    ) -> HwResult<()> {
        let (win_ptr, ext_tex) = match surface {
            MobileNativeSurface::AndroidNativeWindow { window_ptr } => (window_ptr, 0),
            MobileNativeSurface::AndroidExternalOesWindow {
                window_ptr,
                external_tex_id,
            } => (window_ptr, external_tex_id),
            MobileNativeSurface::IosMetalLayer { .. } => {
                return Err(HwError::Unsupported(
                    "AndroidGlesPresenter requires AndroidNativeWindow or AndroidExternalOesWindow"
                        .to_owned(),
                ));
            }
        };
        if win_ptr == 0 || width == 0 || height == 0 {
            return Err(HwError::InvalidInput(
                "attach_surface requires non-null ANativeWindow and non-zero size".to_owned(),
            ));
        }
        let (actual_w, actual_h) = self.egl.attach_window(win_ptr, ext_tex)?;
        self.drawable_w = if actual_w > 0 { actual_w } else { width };
        self.drawable_h = if actual_h > 0 { actual_h } else { height };
        self.scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        self.cursor.invalidate_gpu_texture();
        self.last_src_w = 0;
        self.last_src_h = 0;
        self.attached.store(true, Ordering::Release);
        Ok(())
    }

    fn resize(&mut self, width: u32, height: u32, scale: f32) -> HwResult<()> {
        if width == 0 || height == 0 {
            return Err(HwError::InvalidInput(
                "resize dimensions must be non-zero".to_owned(),
            ));
        }
        self.drawable_w = width;
        self.drawable_h = height;
        if scale.is_finite() && scale > 0.0 {
            self.scale = scale;
        }
        self.re_present_cached_frame();
        Ok(())
    }

    fn set_viewport_transform(&mut self, transform: ViewportTransform) {
        let sanitized = transform.sanitized();
        if sanitized != self.transform {
            self.transform = sanitized;
            self.re_present_cached_frame();
        }
    }

    fn viewport_transform(&self) -> ViewportTransform {
        self.transform
    }

    fn update_cursor(&mut self, cursor: HardwareCursorOverlay) {
        let was_visible = self.cursor.visible();
        let prev_pos = self.cursor.position();
        let prev_hot = self.cursor.hotspot();
        let uploaded = match self.cursor.update(&cursor) {
            CursorUploadAction::UploadTexture {
                width,
                height,
                rgba,
                ..
            } => {
                if self.attached.load(Ordering::Acquire) {
                    let _ = self.egl.upload_cursor(&rgba, width, height);
                }
                true
            }
            CursorUploadAction::PositionOnly => false,
        };
        let now_visible = self.cursor.visible();
        let changed = uploaded
            || was_visible != now_visible
            || (now_visible
                && (self.cursor.position() != prev_pos || self.cursor.hotspot() != prev_hot));
        if changed {
            self.re_present_cached_frame();
        }
    }

    #[allow(clippy::too_many_lines)]
    fn present_hybrid(
        &mut self,
        video_surface: &dyn FrameSurface,
        overlay: Option<HybridOverlayInput<'_>>,
        dirty_rects: &[DirtyRect],
        cas_sharpness: f32,
    ) -> HwResult<GpuComposeTiming> {
        if !self.attached.load(Ordering::Acquire) {
            return Err(HwError::Surface(
                "AndroidGlesPresenter is detached; GPU submit blocked".to_owned(),
            ));
        }
        let t0 = monotonic_now_us();
        let w = video_surface.width();
        let h = video_surface.height();
        let sharpness = sanitize_cas_sharpness(cas_sharpness);

        let (
            lossless,
            mask_arg,
            sharp_tiles,
            video_tiles,
            has_mask,
            tile_size,
            mask_cols,
            mask_rows,
        ) = if let Some(ov) = overlay {
            let (s, v) = ov.validate_and_count(w, h)?;
            (
                Some(ov.lossless_rgba),
                Some((ov.tile_mask_r8, ov.mask_cols, ov.mask_rows)),
                s,
                v,
                true,
                ov.tile_size,
                ov.mask_cols,
                ov.mask_rows,
            )
        } else {
            (None, None, 0, 0, false, 64, 1, 1)
        };

        let reallocated = self.last_src_w != w || self.last_src_h != h;
        let plan = plan_dirty_rect_upload(w, h, dirty_rects, reallocated);
        let rects_slice: &[DirtyRect] = match &plan {
            DirtyUploadPlan::FullFrame => &[],
            DirtyUploadPlan::SubRects(v) => v.as_slice(),
        };

        let params =
            self.build_draw_params(w, h, has_mask, tile_size, mask_cols, mask_rows, sharpness);

        let mut zero_copy = false;
        if let Some(android_surf) = video_surface.as_any().downcast_ref::<AndroidSurface>() {
            match android_surf.backing() {
                AndroidSurfaceBacking::ExternalOes {
                    external_tex_id, ..
                } => {
                    self.egl.draw_external_oes(
                        *external_tex_id,
                        lossless,
                        rects_slice,
                        mask_arg,
                        &params,
                    )?;
                    zero_copy = true;
                }
                AndroidSurfaceBacking::YuvPlanes {
                    bytes,
                    stride,
                    slice_height,
                    color_format,
                    ..
                } => {
                    let s = (*stride).max(w) as usize;
                    let sh = (*slice_height).max(h) as usize;
                    let y_len = s.saturating_mul(sh);
                    if *color_format == 19 {
                        // I420 planar
                        let u_len = s.div_ceil(2).saturating_mul(sh.div_ceil(2));
                        if bytes.len() >= y_len.saturating_add(u_len.saturating_mul(2)) {
                            self.egl.draw_planar(
                                2,
                                &bytes[..y_len],
                                Some(&bytes[y_len..y_len + u_len]),
                                Some(&bytes[y_len + u_len..]),
                                (*stride).max(w),
                                lossless,
                                rects_slice,
                                mask_arg,
                                &params,
                            )?;
                        } else {
                            let needed = PixelFormat::bgra_byte_len(w, h)?;
                            if self.scratch_rgba.len() != needed {
                                self.scratch_rgba.resize(needed, 0);
                            }
                            video_surface.read_rgba_into(&mut self.scratch_rgba)?;
                            self.egl.draw_planar(
                                0,
                                &self.scratch_rgba,
                                None,
                                None,
                                w,
                                lossless,
                                rects_slice,
                                mask_arg,
                                &params,
                            )?;
                        }
                    } else if *color_format != 54
                        && bytes.len() >= y_len.saturating_add(s * (h as usize).div_ceil(2))
                    {
                        // NV12 bi-planar directly into GL_R8 + GL_RG8 textures!
                        self.egl.draw_planar(
                            1,
                            &bytes[..y_len],
                            Some(&bytes[y_len..]),
                            None,
                            (*stride).max(w),
                            lossless,
                            rects_slice,
                            mask_arg,
                            &params,
                        )?;
                    } else {
                        let needed = PixelFormat::bgra_byte_len(w, h)?;
                        if self.scratch_rgba.len() != needed {
                            self.scratch_rgba.resize(needed, 0);
                        }
                        video_surface.read_rgba_into(&mut self.scratch_rgba)?;
                        self.egl.draw_planar(
                            0,
                            &self.scratch_rgba,
                            None,
                            None,
                            w,
                            lossless,
                            rects_slice,
                            mask_arg,
                            &params,
                        )?;
                    }
                }
            }
        } else {
            let needed = PixelFormat::bgra_byte_len(w, h)?;
            if self.scratch_rgba.len() != needed {
                self.scratch_rgba.resize(needed, 0);
            }
            video_surface.read_rgba_into(&mut self.scratch_rgba)?;
            self.egl.draw_planar(
                0,
                &self.scratch_rgba,
                None,
                None,
                w,
                lossless,
                rects_slice,
                mask_arg,
                &params,
            )?;
        }

        self.last_src_w = w;
        self.last_src_h = h;
        let elapsed = monotonic_now_us().saturating_sub(t0);
        Ok(GpuComposeTiming {
            bind_latency_us: 0,
            gpu_compose_us: elapsed,
            readback_us: 0,
            total_us: elapsed,
            width: w,
            height: h,
            surface_id: 0,
            zero_copy,
            cas_applied: sharpness > 0.001,
            hybrid_mask_applied: has_mask,
            sharp_tiles,
            video_tiles,
        })
    }

    fn present_rgba_dirty(
        &mut self,
        rgba: &[u8],
        width: u32,
        height: u32,
        dirty_rects: &[DirtyRect],
    ) -> HwResult<GpuComposeTiming> {
        if !self.attached.load(Ordering::Acquire) {
            return Err(HwError::Surface(
                "AndroidGlesPresenter is detached; GPU submit blocked".to_owned(),
            ));
        }
        let needed = PixelFormat::bgra_byte_len(width, height)?;
        if rgba.len() < needed {
            return Err(HwError::InvalidInput(format!(
                "rgba buffer too small: need {needed}, got {}",
                rgba.len()
            )));
        }
        let t0 = monotonic_now_us();
        let reallocated = self.last_src_w != width || self.last_src_h != height;
        let plan = plan_dirty_rect_upload(width, height, dirty_rects, reallocated);
        let rects_slice: &[DirtyRect] = match &plan {
            DirtyUploadPlan::FullFrame => &[],
            DirtyUploadPlan::SubRects(v) => v.as_slice(),
        };
        let params = self.build_draw_params(width, height, false, 64, 1, 1, 0.0);
        self.egl
            .draw_planar(0, rgba, None, None, width, None, rects_slice, None, &params)?;
        self.last_src_w = width;
        self.last_src_h = height;
        let elapsed = monotonic_now_us().saturating_sub(t0);
        Ok(GpuComposeTiming {
            bind_latency_us: 0,
            gpu_compose_us: elapsed,
            readback_us: 0,
            total_us: elapsed,
            width,
            height,
            surface_id: 0,
            zero_copy: false,
            cas_applied: false,
            hybrid_mask_applied: false,
            sharp_tiles: 0,
            video_tiles: 0,
        })
    }

    fn read_last_frame_bgra_into(&mut self, dst: &mut [u8]) -> HwResult<(u32, u32)> {
        if !self.attached.load(Ordering::Acquire) {
            return Err(HwError::Surface(
                "AndroidGlesPresenter is detached; FBO readback unavailable".to_owned(),
            ));
        }
        self.egl.read_last_frame_fbo_pbo_bgra(dst)
    }

    fn is_attached(&self) -> bool {
        self.attached.load(Ordering::Acquire)
    }

    fn detach_sync(&mut self) {
        self.attached.store(false, Ordering::Release);
        self.last_src_w = 0;
        self.last_src_h = 0;
        self.egl.detach_sync_inner();
        self.cursor.invalidate_gpu_texture();
    }
}
