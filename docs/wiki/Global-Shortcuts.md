### Overview

<sup>Since: next release</sup>

Applications can add hotkeys that work across the desktop using the [Global Shortcuts portal](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.GlobalShortcuts.html) or the [xx-hotkey-v1] Wayland protocol.
For example, Discord uses the portal for their keybinds like push-to-talk.

This page describes hotkeys registered by applications; for niri binds see [the Key Bindings page](./Configuration:-Key-Bindings.md).

<video controls src="https://github.com/user-attachments/assets/9ee9657d-76b0-4679-980e-10da85f5de15">

https://github.com/user-attachments/assets/9ee9657d-76b0-4679-980e-10da85f5de15

</video>

### Global Shortcuts portal

For the global shortcuts portal to work, you need the following:

* A working `xdg-desktop-portal-gnome`. See [Important Software](./Important-Software.md#portals).
* Either `gnome-control-center`, or [Dux Modular Shell] (DMS) starting from v2.2.

`gnome-control-center` or DMS are necessary because they provide the confirmation dialog, storage, and configuration for shortcuts.

If both are installed, DMS should take precedence.
You can tell which one handles the shortcuts by the appearance of the shortcut confirmation dialog.

To see and configure the global shortcuts, use the matching settings application: GNOME Settings for shortcuts added via `gnome-control-center`, or Dux Settings for shortcuts added via DMS.
The GNOME Settings GUI normally refuses to run outside GNOME since many panels are GNOME-specific, but you can still launch it by overriding the environment variable:

```sh
$ XDG_CURRENT_DESKTOP=GNOME gnome-control-center
```

### xx-hotkey-v1

Applications can also use the [xx-hotkey-v1] Wayland protocol to register global shortcuts.
No special setup is necessary and there's no confirmation dialog.

>[!NOTE]
>
> Since niri doesn't currently have any confirmation for xx-hotkey-v1, this protocol is not exposed to sandboxed clients (such as Flatpak apps).
> Those apps should use the global shortcuts portal instead.

<video controls src="https://github.com/user-attachments/assets/fd93d928-4572-4b90-8b9d-395af0c1a1b4">

https://github.com/user-attachments/assets/fd93d928-4572-4b90-8b9d-395af0c1a1b4

</video>

[xx-hotkey-v1]: https://wayland.app/protocols/xx-hotkey-v1
[Dux Modular Shell]: https://duxlabs.dev/
