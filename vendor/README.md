# vendor/

A patched copy of one dependency, and nothing else.

## `eframe` 0.36.2

**What was changed:** one line in `src/native/glow_integration.rs` -
`glutin_winit::ApiPreference::FallbackEgl` became `PreferEgl`.

**Why:** on Kylin V10 SP1 (aarch64, Mesa 20.0.8, `virtio_gpu`) the application
did not open a window at all. Two separate failures, both confirmed on the
target machine:

1. `wgpu` cannot run there. It finds a Vulkan device and then dies creating the
   compute pipelines its GL backend needs
   (`The selected version doesn't support Features(BUFFER_STORAGE |
   COMPUTE_SHADER | DYNAMIC_ARRAY_SIZE)`), including with `WGPU_BACKEND=gl`.
   `src/main.rs` therefore picks eframe's glow (plain OpenGL) renderer when the
   system Mesa predates 21.
2. glow still failed, because `FallbackEgl` tries **GLX first**. `glXCreateContext`
   returns an error on that machine and winit aborts in `XMapRaised` with
   `GLXBadContextTag` before the EGL fallback runs. EGL works there - a plain C
   program creating an EGL context on the same display succeeds - so EGL has to
   be tried first.

**Scope:** the glow path only. The wgpu path, which Windows uses, is upstream's
code untouched. Nothing else in the crate was modified, and `Cargo.toml.orig`
was removed because the packaged copy does not need it.

**Removing this:** delete `vendor/eframe`, drop the `[patch.crates-io]` block
from `Cargo.toml`, and rebuild. Before doing that, check that the platform still
starts: if eframe has switched to EGL-first upstream, or Kylin ships a Mesa new
enough for wgpu, the patch is no longer needed.

Upstream issue to file: eframe should not hard-abort when the GLX context
fails; it should fall through to EGL as `FallbackEgl` promises.
