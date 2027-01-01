# GPUs

## Power management

<sup>Since: next release</sup>

Niri pauses idle secondary DRM devices after 10 seconds without outputs, active leases, or non-desktop connectors.
The primary rendering GPU stays active.
The kernel decides whether an idle GPU can enter runtime suspend; other clients or driver allocations can keep it awake.
Render offload clients, such as games run with `DRI_PRIME=1`, open and wake the GPU themselves.

Niri initializes a secondary renderer when it first enables a desktop output on that GPU. Outputs use local buffers when the device has a renderer. Display-only devices use buffers from the primary GPU.

When a secondary GPU becomes idle, niri drops its renderer so its EGL allocations do not prevent runtime suspend.

After a VT switch or system sleep, niri leaves a suspended GPU asleep if its last scan was complete and all displays were disconnected. A device event during the pause or the `force-disable-connectors-on-resume` debug option forces a new probe.

Niri opens the render node in the background before adding or resuming a secondary GPU. Opening the node can succeed while the GPU is still asleep. Connector probing, EGL initialization, and modesetting still run on the compositor thread.

For NVIDIA devices detected through the DRM sysfs driver link, niri keeps the secondary renderer and skips idle suspend when video memory preservation is disabled or its setting cannot be read.
The setting is `NVreg_PreserveVideoMemoryAllocations=1` (shown as `PreserveVideoMemoryAllocations` in `/proc/driver/nvidia/params`).

If an output is detected but stays disabled and the log reports an EGL initialization error, check whether niri inherited `__EGL_VENDOR_LIBRARY_FILENAMES`. Restricting EGL to Mesa can prevent niri from using a display wired to an NVIDIA GPU. To apply the restriction only to programs launched by niri, set it in the `environment` block and let the compositor discover EGL vendors automatically. Changes to the compositor's own environment require restarting niri.

If secondary outputs fail to light up or render correctly, try the [`disable-idle-drm-device-suspend`](./Configuration:-Debug-Options.md#disable-idle-drm-device-suspend) debug flag:

```kdl
debug {
    disable-idle-drm-device-suspend
}
```

This keeps secondary GPUs and their renderers active without reconnecting outputs or revoking DRM leases.

A GPU that returns at the same DRM node can drive desktop displays again. If the node previously offered DRM leases, restart niri to offer leases again. This applies after unplugging the GPU or removing and restoring it with [`ignore-drm-device`](./Configuration:-Debug-Options.md#ignore-drm-device). Clients can still hold lease objects from before the removal.

### Checking GPU power status

Find the GPU's PCI address with `lspci -D`.
For example, for a GPU at `0000:03:00.0`:

```sh
cat /sys/bus/pci/devices/0000:03:00.0/power/runtime_status
cat /sys/bus/pci/devices/0000:03:00.0/power_state
```

A value of `suspended` means the device entered runtime suspend.
Check `power_state` for the reported PCI state, such as `D3hot` or `D3cold`. Neither value measures power consumption.
