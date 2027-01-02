use crate::backend::util::fs::{finish_cleanup, release_mountpoint};
use crate::{
    backend::{mounts::generate_cryptdata, provisioners::filesystem::FileSystemProvisionerModule},
    prelude::*,
};

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct Bootc {
    pub imgref: String,
    pub target_imgref: Option<String>,
    pub enforce_sigpolicy: bool,
    pub kargs: Vec<String>,
    pub args: Vec<String>,
}

impl Bootc {
    /// Native Composefs uses the mounted persistent configuration and inline finalization.
    pub const COMPOSEFS_POSTINSTALL: bool = true;

    pub(crate) fn uses_composefs(&self) -> bool {
        self.args.iter().any(|arg| arg == "--composefs-backend")
    }

    fn has_mount(help: &str) -> bool {
        help.lines()
            .any(|line| line.split_whitespace().next() == Some("mount"))
    }

    pub(crate) fn use_deployment_mount(&self) -> Result<bool> {
        let deferred = self.args.iter().any(|arg| arg == "--skip-finalize");
        if self.uses_composefs() && deferred {
            bail!("native composefs requires to-filesystem to finalize the installation");
        }
        if !deferred && !self.uses_composefs() {
            return Ok(false);
        }
        let help = Command::new("bootc").args(["install", "--help"]).output()?;
        if !help.status.success() {
            bail!(
                "could not determine bootc install capabilities: {}",
                help.status
            );
        }
        let supported = Self::has_mount(std::str::from_utf8(&help.stdout)?);
        if self.uses_composefs() && !supported {
            bail!("native composefs requires bootc install mount");
        }
        Ok(supported)
    }

    pub(crate) fn with_deployment<R, F>(sysroot: &Path, mut run: R, configure: F) -> Result<()>
    where
        R: FnMut(&mut Command) -> Result<()>,
        F: FnOnce(&Path) -> Result<()>,
    {
        // TempDir's recursive cleanup must never traverse a still-mounted deployment.
        let target = tempfile::Builder::new()
            .prefix(".readymade-deployment-")
            .tempdir_in(sysroot)?
            .keep();
        let inside = Path::new("/").join(target.strip_prefix(sysroot)?);
        let result = run(Command::new("bootc")
            .args(["install", "mount", "--sysroot"])
            .arg(sysroot)
            .arg("--latest")
            .arg(&target))
        .and_then(|()| configure(&inside));
        let unmount = run(Command::new("umount").args(["-R", "--"]).arg(&target));
        let result = finish_cleanup(result, unmount.wrap_err("unmounting the bootc deployment"));
        release_mountpoint(result, &target)
    }

    /// Call bootc to copy the contents of the container into the target.
    ///
    /// The caller must verify that `self.copy_mode.is_bootc()`.
    #[allow(clippy::unwrap_in_result, clippy::needless_pass_by_value)]
    pub fn bootc_copy(&self, target_root: &Path, cryptdata: Option<CryptData>) -> Result<()> {
        let imgref = &self.imgref;
        let target_imgref = &self.target_imgref;
        let enforce_sigpolicy = &self.enforce_sigpolicy;
        let kargs = &self.kargs;
        let args = &self.args;
        tracing::info!(imgref=?self.imgref, "running bootc install to-filesystem");

        let cmd = Command::new("bootc")
            .args(["install", "to-filesystem", "--source-imgref", imgref])
            .args(cryptdata.iter().flat_map(|data| {
                data.cmdline_opts
                    .iter()
                    .flat_map(|opt| ["--karg", opt.as_str()])
            }))
            .arg(target_root)
            .args(
                target_imgref
                    .iter()
                    .flat_map(|a| ["--target-imgref", a.as_str()]),
            )
            .args(kargs.iter().flat_map(|e| ["--karg", e.as_str()]))
            .args(enforce_sigpolicy.then_some("--enforce-container-sigpolicy"))
            .args(args)
            .status()
            .context("fail to execute bootc")?;
        if !cmd.success() {
            bail!("`bootc install to-filesystem` failed: {:?}", cmd.code());
        }

        Ok(())
    }

    /// Complete an installation started with `bootc install to-filesystem
    /// --skip-finalize`.
    ///
    /// Finalize the physical sysroot only after post-install mounts have gone away.
    fn bootc_finalize(mountpoint: &Path) -> Result<()> {
        let status = Self::bootc_finalize_command(mountpoint)
            .status()
            .context("failed to execute `bootc install finalize`")?;
        if !status.success() {
            bail!("`bootc install finalize` failed: {:?}", status.code());
        }
        Ok(())
    }

    fn bootc_finalize_command(mountpoint: &Path) -> Command {
        let mut command = Command::new("bootc");
        command.args(["install", "finalize"]).arg(mountpoint);
        command
    }

    fn with_sysroot<F>(
        playbook: &crate::playbook::Playbook,
        mounts: &Mounts,
        action: F,
    ) -> Result<()>
    where
        F: FnOnce(&Path) -> Result<()>,
    {
        // bootc overlays /tmp with a private tmpfs while preparing an external
        // source image. A target mounted below /tmp would become hidden, and
        // the subsequent unmount would fail with EINVAL. /run remains visible
        // for the complete bootc invocation.
        let root = tempfile::Builder::new()
            .prefix("readymade-bootc-")
            .tempdir_in("/run")?
            .keep();
        let result = mounts
            .mount_all(
                &root,
                playbook
                    .encryption
                    .as_ref()
                    .map(|e| e.encryption_key.as_str()),
            )
            .wrap_err("mounting target filesystems for bootc")
            .and_then(|()| action(&root));
        // Finalize may already have remounted or detached the target. The
        // Mount abstraction treats EINVAL/ENOENT as an idempotent success.
        let unmounted = mounts.umount_all(&root);
        let result = finish_cleanup(
            result,
            unmounted.wrap_err("unmounting target filesystems after bootc"),
        );
        release_mountpoint(result, &root)
    }
}

impl FileSystemProvisionerModule for Bootc {
    fn run(&self, playbook: &crate::playbook::Playbook, mounts: &Mounts) -> Result<()> {
        Self::with_sysroot(playbook, mounts, |root| {
            self.bootc_copy(root, generate_cryptdata(mounts)?)
        })
    }

    fn cleanup(&self, playbook: &crate::playbook::Playbook, mounts: &Mounts) -> Result<()> {
        // bootc 1.17's separate install finalize command requires an OSTree deployment.
        if self.uses_composefs() {
            return Ok(());
        }
        Self::with_sysroot(playbook, mounts, Self::bootc_finalize)
    }
}

#[cfg(test)]
mod tests {
    use super::Bootc;
    use color_eyre::eyre::eyre;
    use std::ffi::OsStr;
    use std::path::Path;

    #[test]
    fn only_the_install_mount_subcommand_enables_the_new_path() {
        assert!(Bootc::has_mount(
            "Commands:\n  mount    Mount a deployment\n"
        ));
        assert!(!Bootc::has_mount(
            "  to-filesystem    Install to a mount point\n  mount-other\n"
        ));
    }

    #[test]
    fn unmounts_the_offline_deployment_even_when_postinstall_fails() {
        let root = tempfile::tempdir().unwrap();
        let mut commands = Vec::new();
        let result = Bootc::with_deployment(
            root.path(),
            |command| {
                commands.push(
                    std::iter::once(command.get_program())
                        .chain(command.get_args())
                        .map(OsStr::to_owned)
                        .collect::<Vec<_>>(),
                );
                Ok(())
            },
            |target| {
                assert!(target.is_absolute());
                assert!(root.path().join(target.strip_prefix("/").unwrap()).is_dir());
                Err(eyre!("postinstall failed"))
            },
        );
        assert_eq!(result.unwrap_err().to_string(), "postinstall failed");
        let [mount, unmount] = commands.as_slice() else {
            panic!("expected a mount and an unmount");
        };
        let target = mount.last().unwrap();
        assert_eq!(
            *mount,
            ["bootc", "install", "mount", "--sysroot"]
                .map(OsStr::new)
                .into_iter()
                .chain([root.path().as_os_str(), OsStr::new("--latest"), target])
                .collect::<Vec<_>>()
        );
        assert_eq!(
            *unmount,
            [
                OsStr::new("umount"),
                OsStr::new("-R"),
                OsStr::new("--"),
                target
            ]
        );
        assert_eq!(root.path().read_dir().unwrap().count(), 0);
    }

    #[test]
    fn a_failed_cleanup_preserves_both_errors_and_the_target_contents() {
        let root = tempfile::tempdir().unwrap();
        let result = Bootc::with_deployment(
            root.path(),
            |command| {
                if command.get_program() == "umount" {
                    return Err(eyre!("device busy"));
                }
                Ok(())
            },
            |inside| {
                let target = root.path().join(inside.strip_prefix("/")?);
                std::fs::write(target.join("preserve"), "user data")?;
                Err(eyre!("configuration failed"))
            },
        );
        let message = format!("{:#}", result.unwrap_err());
        assert!(message.contains("configuration failed"));
        assert!(message.contains("device busy"));
        let target = root
            .path()
            .read_dir()
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert_eq!(
            std::fs::read_to_string(target.join("preserve")).unwrap(),
            "user data"
        );
    }

    #[test]
    fn mount_and_unmount_failures_stop_the_installation() {
        for failure in ["bootc", "umount"] {
            let root = tempfile::tempdir().unwrap();
            let mut configured = false;
            let result = Bootc::with_deployment(
                root.path(),
                |command| {
                    if command.get_program() == failure {
                        return Err(eyre!("command failed"));
                    }
                    Ok(())
                },
                |_| {
                    configured = true;
                    Ok(())
                },
            );
            assert!(result.is_err());
            assert_eq!(configured, failure == "umount");
        }
    }

    #[test]
    fn finalizes_the_customized_target_with_bootc() {
        let command = Bootc::bootc_finalize_command(Path::new("/mnt/target"));
        assert_eq!(command.get_program(), OsStr::new("bootc"));
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["install", "finalize", "/mnt/target"].map(OsStr::new)
        );
    }
}
