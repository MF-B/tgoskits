//! Read-only Linux thermal class attributes for the RK3576 monitor.

use alloc::{format, string::String, sync::Arc};

use ax_driver::soc::thermal::{self, ZONE_TYPES};
use axfs_ng_vfs::{NodePermission, VfsError, VfsResult};

use super::ClassSubsystemDir;
use crate::pseudofs::{
    DirMaker, DirMapping, SeqObject, SimpleDir, SimpleFileOps, SimpleFs, SpecialFsFile,
};

const ZONES: [&str; ZONE_TYPES.len()] = [
    "thermal_zone0",
    "thermal_zone1",
    "thermal_zone2",
    "thermal_zone3",
    "thermal_zone4",
    "thermal_zone5",
];

pub(super) fn subsystem() -> Option<&'static str> {
    thermal::is_present().then_some("thermal")
}

pub(super) fn class_dir(fs: Arc<SimpleFs>) -> DirMaker {
    SimpleDir::new_maker(
        fs.clone(),
        Arc::new(ClassSubsystemDir::new(fs, "thermal", &ZONES)),
    )
}

fn attribute(fs: Arc<SimpleFs>, ops: impl SimpleFileOps) -> Arc<SpecialFsFile<SeqObject>> {
    SpecialFsFile::new_regular_with_perm(
        fs,
        SeqObject::new(ops),
        NodePermission::from_bits_truncate(0o444),
    )
}

fn temperature_text(sample: Result<i32, thermal::SensorError>) -> VfsResult<String> {
    let mc = sample.map_err(|_| VfsError::Io)?;
    Ok(format!("{mc}\n"))
}

pub(super) fn virtual_dir(fs: Arc<SimpleFs>) -> DirMaker {
    let mut zones = DirMapping::new();
    for (channel, name) in ZONES.into_iter().enumerate() {
        let mut attrs = DirMapping::new();
        attrs.add(
            "type",
            attribute(fs.clone(), move || Ok(format!("{}\n", ZONE_TYPES[channel]))),
        );
        attrs.add(
            "temp",
            attribute(fs.clone(), move || {
                temperature_text(thermal::temperature_mc(channel))
            }),
        );
        zones.add(name, SimpleDir::new_maker(fs.clone(), Arc::new(attrs)));
    }
    SimpleDir::new_maker(fs, Arc::new(zones))
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use ax_fs_ng::vfs::FsContext;
    use axfs_ng_vfs::Mountpoint;

    use super::*;

    #[test]
    fn thermal_text_reports_signed_millidegrees_or_io_error() {
        assert_eq!(temperature_text(Ok(-1250)).unwrap(), "-1250\n");
        assert_eq!(temperature_text(Ok(0)).unwrap(), "0\n");
        assert_eq!(temperature_text(Ok(37923)).unwrap(), "37923\n");
        assert_eq!(
            temperature_text(Err(thermal::SensorError::Unavailable)),
            Err(VfsError::Io)
        );
    }

    #[test]
    fn thermal_class_links_resolve_to_read_only_attributes() {
        // Assemble the real class links and targets without installing a
        // fake global hardware controller in the host test process.
        let fs = SimpleFs::new_with("sysfs".into(), 0x62656572, |fs| {
            let mut class = DirMapping::new();
            class.add("thermal", class_dir(fs.clone()));
            let mut devices = DirMapping::new();
            let mut virt = DirMapping::new();
            virt.add("thermal", virtual_dir(fs.clone()));
            devices.add("virtual", SimpleDir::new_maker(fs.clone(), Arc::new(virt)));
            let mut root = DirMapping::new();
            root.add("class", SimpleDir::new_maker(fs.clone(), Arc::new(class)));
            root.add(
                "devices",
                SimpleDir::new_maker(fs.clone(), Arc::new(devices)),
            );
            SimpleDir::new_maker(fs, Arc::new(root))
        });
        let ctx = FsContext::new(Mountpoint::new_root(&fs).root_location());
        for zone in ZONES {
            for attr in ["type", "temp"] {
                let file = ctx
                    .resolve(format!("/class/thermal/{zone}/{attr}"))
                    .unwrap();
                assert_eq!(file.metadata().unwrap().mode.bits(), 0o444);
                let node = file.entry().as_file().unwrap();
                assert!(node.write_at(b"0", 0).is_err());
            }
        }
        assert!(matches!(
            ctx.resolve("/class/thermal/thermal_zone6"),
            Err(VfsError::NotFound)
        ));
    }
}
