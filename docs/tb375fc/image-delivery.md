<!--
SPDX-FileCopyrightText: 2026 buntOS contributors
SPDX-License-Identifier: GPL-3.0-or-later
-->

# TB375FC clean image and one-time trial

## Build a clean root

Run `tools/image/build.sh lenovo-tb375fc` in the Linux build VM. The default output directory is
`~/buntos-build/lenovo-tb375fc`. The board profile includes the tablet's kernel, Mesa, UPower,
VA-API and libcamera packages, plus Firefox ESR, PackageKit and Flatpak. The standalone Linux root
partition is `buntos.root-arm64.raw`. LK uses the matching Android-format boot components described in
[the board README](../../bsp/lenovo-tb375fc/README.md). The raw root is a build output for a provisioned
Linux partition. [The fastboot tool](../../tools/install/README.md) supports checks, slot switching
and `boot_b` repair. First-time partition provisioning remains a separate manual procedure.

The image installs the shared `tb-app-launch` and `tb-webapp-launch` scripts in `/usr/local/bin`.
The first-boot greeter creates the desktop user. To add a local website launcher, run
`tb-webapp-install APP_ID 'Display name' 'https://site.example.invalid/path'` as that desktop user.
Use your approved BOS or OA address in place of the example. Each shortcut belongs to that user's
desktop and an existing shortcut with the same ID is preserved.

Keep workplace browser data, Wi-Fi and tailnet credentials, HUD, screenshot and Agent Hub settings
in the installed user's own configuration. If configuring a fresh installation, set up each tool
under the intended account and enroll it with its normal authentication flow.

## USB recovery and optional network fallback

USB SSH requires the development boot option `buntos.usbdebug=1` and an authorized root public key.
It binds to `172.16.42.1` and authenticates with public keys. Provision the public key with
`systemd.set_credential_binary=ssh.authorized_keys.root:<base64-public-key>` or install it locally into
`/root/.ssh/authorized_keys` with mode 0600 and restart `buntos-usb-sshd.service`. The passwordless
development serial shell requires `buntos.usbshell=1` as an additional explicit choice. The release boot
profile defaults to having these developer services inactive. A workstation on the release kernel
can opt in locally with `sudo buntos-usb-workstation /path/to/workstation.pub` and
`sudo systemctl daemon-reload && sudo systemctl start buntos-usb-gadget.service buntos-usb-sshd.service`.
Supply one Ed25519 public key from the authorized host. This opt-in enables the gadget and key-only
SSH while the release serial shell stays inactive.

The root contains `/usr/local/sbin/tb-usb-net-fallback` and its systemd unit. Enable it selectively
on a USB-enabled installation after the site has provided the compatible `/usr/bin/verge-mihomo`
binary and the Mac USB SOCKS gateway. The host helper is
[mac-usb-socks5.py](../../tools/tb375fc/mac-usb-socks5.py). To use a non-default USB gateway address or
port, set `MAC_USB_IP` or `MAC_USB_SOCKS_PORT` in a root-owned `/etc/buntos/usb-net-fallback.conf`.
Then run `sudo systemctl enable --now tb-usb-net-fallback.service`. USB SSH remains available on
its own service when `tb-usb-net-fallback.service` is disabled.

## Stage a trial and return to the installed root

1. Verify the existing root uses the Btrfs `boot.conf` layout with the boot and recovery tools
   from this version. On a development boot, confirm public-key SSH over USB before scheduling a trial.
   Record `uname -r`, `buntos-bootconf status` and `buntos-factory status`. The current default must be
   the running root. Use the kernel package whose release matches the running kernel and a verified
   board firmware bundle already stored by the installer. The trial uses the installed boot image.
2. In the build VM, run `sudo tools/image/factory-image.sh --kernel MATCHING_KERNEL_DEB`. Use
   `--root` if the raw root is outside the default output path. The result contains a compressed
   Btrfs stream, its uncompressed SHA-256 and length, the image version and the commands in `trial.txt`.
3. Run the two commands in `trial.txt` over the developer USB connection. `receive --trial` validates
   and places the image under `trials/<version>`. `try --trial <version>` verifies the exact candidate
   and schedules one boot into `roots/trial-<version>`, with the current default and stored factory
   images retained. A device that shares `@home` between roots must use a disposable installation
   for the clean trial so first-boot account setup cannot write to the current user's files.
   If the running root lacks the `--trial` CLI, use a disposable installation with the current tool.
   To provision a release trial for USB SSH, use
   `buntos-factory try --trial VERSION --usb-key /path/to/workstation.pub` in place of the generated
   try command. Put the authorized host's public key at that path on the existing root and use the
   current `buntos-usb-workstation` tool there. Each clean root generates its own SSH host keys.
   Verify the trial host's fingerprint from its local console when adding it to your SSH client.
4. Reboot normally into the candidate. Verify the login screen and initial touch, the USB SSH connection
   with the expected boot profile and public key, Wi-Fi and optional tailnet connectivity, Firefox with
   the approved BOS and OA sites, PackageKit authorization, lock screen and face unlock, and AI input.
   Verify the release profile keeps USB SSH inactive on a clean root until the workstation opt-in.
   Hardware checks require the tablet.
5. Reboot normally again and confirm `buntos-bootconf status` reports the original default root.
   The previous root also returns on the next start if the candidate fails. Use
   `buntos-bootconf cancel` to cancel a pending trial before rebooting.

The factory reset path and the normal `buntos-factory receive` command still manage the permanent
factory image. For in-place package upgrades, use `/usr/libexec/buntos/apt-guard list` and
`/usr/libexec/buntos/apt-guard rollback <snapshot>`. Its TB375FC hook checks or restores the matching
slot-b boot image before changing the root. Use the incremental deployment tool for an existing
workstation whose accounts and settings must stay in place.
