#!/bin/bash
installkernel() {
    instmods erofs overlay
}
check() {
    # We are never installed by default; see 10-bootc-base.conf
    # for how base images can opt in.
    return 255
}
depends() {
    return 0
}
install() {
    local service=bootc-root-setup.service
    dracut_install /usr/lib/bootc/initramfs-setup
    inst_simple "${systemdsystemunitdir}/${service}"
    # Required, not wanted: initrd-parse-etc.service, the only way on to
    # switch-root, requires initrd-root-fs.target. If the root setup fails,
    # the target must fail with it, so the boot cannot continue into the
    # unverified /sysroot once the emergency shell returns (dracut's
    # emergency.service starts the default target again when it exits,
    # and sulogin returns at once when root is locked).
    mkdir -p "${initdir}${systemdsystemunitdir}/initrd-root-fs.target.requires"
    ln_r "${systemdsystemunitdir}/${service}" \
        "${systemdsystemunitdir}/initrd-root-fs.target.requires/${service}"

    return 0
}
