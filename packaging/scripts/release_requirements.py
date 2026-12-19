"""Files needed by the documented archive installation and recovery workflow."""
REQUIRED_FILES = frozenset({
    "bin/kvm-server", "bin/hid-agent", "bin/capture-agent", "web/index.html",
    "LICENSE", "NOTICE", "README.md", "Cargo.lock", "web-package-lock.json",
    "third-party-notices/README.txt", "third-party-notices/inventory.json",
    "packaging/scripts/install.sh", "packaging/scripts/upgrade.sh",
    "packaging/scripts/rollback.sh", "packaging/scripts/uninstall.sh",
    "packaging/scripts/backup-state.py", "packaging/scripts/verify-release.py",
    "packaging/scripts/release_requirements.py",
    "packaging/hidg/configfs-hidg.sh", "packaging/configfs/hid.conf.example",
    "packaging/systemd/ohmykvm.service", "packaging/systemd/ohmykvm-hid.service",
    "packaging/systemd/ohmykvm-hid-agent.service",
    "packaging/systemd/ohmykvm-capture-agent.service",
    "packaging/systemd/ohmykvm.sysusers", "packaging/systemd/ohmykvm.tmpfiles",
    "packaging/ohmykvm.env.example",
    "docs/DEPLOYMENT.md", "docs/HARDWARE_BRINGUP.md", "docs/PROJECT_PLAN.md",
    "docs/PROTOCOL.md", "docs/RELEASE_CANDIDATE.md", "docs/THIRD_PARTY.md",
})
