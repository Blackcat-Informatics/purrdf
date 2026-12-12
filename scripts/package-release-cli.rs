// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Assemble and exercise the four Linux CLI distribution formats.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Error, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const PLATFORM_TABLE: &str = include_str!("release-cli-platforms.tsv");
const SUPPORTED_TARGETS: [&str; 2] = ["aarch64-unknown-linux-musl", "x86_64-unknown-linux-musl"];

struct Platform {
    deb: &'static str,
    rpm: &'static str,
    elf: &'static str,
    deb_asset: &'static str,
    rpm_asset: &'static str,
    tar_asset: &'static str,
    flat_asset: &'static str,
}

fn platform_from_manifest(
    target: &str,
    version: &str,
    manifest: &'static str,
) -> io::Result<Platform> {
    let mut targets = BTreeSet::new();
    let mut assets = BTreeSet::new();
    let mut selected = None;
    for (index, row) in manifest.lines().enumerate() {
        if row.starts_with('#') {
            continue;
        }
        let invalid = || {
            Error::other(format!(
                "invalid CLI release inventory row {} in release-cli-platforms.tsv",
                index + 1
            ))
        };
        let fields: Vec<_> = row.split('\t').collect();
        let &[
            name,
            deb,
            rpm,
            elf,
            deb_asset,
            rpm_asset,
            tar_asset,
            flat_asset,
        ] = fields.as_slice()
        else {
            return Err(invalid());
        };
        if fields.contains(&"") || !targets.insert(name) {
            return Err(invalid());
        }
        for (asset, extension) in [
            (deb_asset, ".deb"),
            (rpm_asset, ".rpm"),
            (tar_asset, ".tar.bz2"),
            (flat_asset, ".bz2"),
        ] {
            let expanded = asset.replace("{version}", version);
            if !asset.starts_with("purrdf")
                || !asset.ends_with(extension)
                || asset.matches("{version}").count() != 1
                || !expanded
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_.-+".contains(&byte))
                || !assets.insert(expanded)
            {
                return Err(invalid());
            }
        }
        if name == target {
            selected = Some(Platform {
                deb,
                rpm,
                elf,
                deb_asset,
                rpm_asset,
                tar_asset,
                flat_asset,
            });
        }
    }
    if !targets.into_iter().eq(SUPPORTED_TARGETS) {
        return Err(Error::other(
            "CLI release inventory must name both supported Linux musl targets",
        ));
    }
    selected.ok_or_else(|| Error::other(format!("unsupported CLI release target {target}")))
}

fn command(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    command.env("LC_ALL", "C").env("TZ", "UTC");
    command
}

fn output(command: &mut Command) -> io::Result<Vec<u8>> {
    let result = command
        .output()
        .map_err(|cause| Error::other(format!("could not run {command:?}: {cause}")))?;
    if !result.status.success() {
        return Err(Error::other(format!(
            "{command:?} returned {}\n{}{}",
            result.status,
            String::from_utf8_lossy(&result.stderr),
            String::from_utf8_lossy(&result.stdout),
        )));
    }
    Ok(result.stdout)
}

fn verify_cli(binary: &Path, version: &str, platform: &Platform) -> io::Result<()> {
    let elf = output(
        command("readelf")
            .args(["--file-header", "--program-headers", "--dynamic"])
            .arg(binary),
    )?;
    let elf = String::from_utf8_lossy(&elf);
    if !elf.lines().any(|line| {
        line.strip_prefix("  Machine:")
            .is_some_and(|machine| machine.trim() == platform.elf)
    }) || elf
        .lines()
        .any(|line| line.trim_start().starts_with("INTERP") || line.contains("(NEEDED)"))
    {
        return Err(Error::other(
            "expected a static ELF for the selected architecture",
        ));
    }
    if output(command(binary).arg("--version"))? != format!("purrdf {version}\n").as_bytes() {
        return Err(Error::other("CLI version differs from the package version"));
    }
    Ok(())
}

fn assemble_tree(
    root: &Path,
    binary: &Path,
    notices: &Path,
    bin: &str,
    license: &str,
) -> io::Result<()> {
    let executable = root.join(bin);
    fs::create_dir_all(
        executable
            .parent()
            .ok_or_else(|| Error::other("missing bin directory"))?,
    )?;
    fs::copy(binary, &executable)?;
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o755))?;
    let destination = root.join(license);
    fs::create_dir_all(&destination)?;
    output(
        command("cp")
            .arg("-R")
            .arg(notices.join("."))
            .arg(&destination),
    )?;
    Ok(())
}

fn same_tree(expected: &Path, actual: &Path, bin: &str) -> io::Result<()> {
    output(command("diff").arg("-r").arg(expected).arg(actual))?;
    if fs::metadata(actual.join(bin))?.permissions().mode() & 0o777 != 0o755 {
        return Err(Error::other("extracted CLI does not have mode 0755"));
    }
    Ok(())
}

fn verify_notices(directory: &Path) -> io::Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            verify_notices(&entry.path())?;
        } else if !kind.is_file() {
            return Err(Error::other(format!(
                "recipient notice is not a regular file: {:?}",
                entry.path()
            )));
        }
    }
    Ok(())
}

fn deb(
    binary: &Path,
    notices: &Path,
    version: &str,
    platform: &Platform,
    epoch: &str,
    work: &Path,
) -> io::Result<PathBuf> {
    let name = platform.deb_asset.replace("{version}", version);
    let artifact = work.join(name);
    let root = work.join("deb");
    let metadata = root.join("DEBIAN");
    let bin = "usr/bin/purrdf";
    assemble_tree(&root, binary, notices, bin, "usr/share/licenses/purrdf")?;
    fs::create_dir_all(root.join("usr/share/doc/purrdf"))?;
    fs::copy(
        notices.join("NOTICE.txt"),
        root.join("usr/share/doc/purrdf/copyright"),
    )?;
    fs::create_dir(&metadata)?;
    let control = format!(
        "Package: purrdf\nVersion: {version}\nArchitecture: {}\nMaintainer: Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>\nSection: utils\nPriority: optional\nHomepage: https://github.com/Blackcat-Informatics/purrdf\nDescription: RDF 1.2 command-line toolkit\n Parse, validate, query and transform RDF datasets.\n",
        platform.deb,
    );
    fs::write(metadata.join("control"), &control)?;
    output(
        command("dpkg-deb")
            .env("SOURCE_DATE_EPOCH", epoch)
            .args(["--root-owner-group", "-Zgzip", "--build"])
            .arg(&root)
            .arg(&artifact),
    )?;
    if output(command("dpkg-deb").arg("--field").arg(&artifact))? != control.as_bytes() {
        return Err(Error::other("Debian package metadata changed"));
    }
    let extracted = work.join("deb-extracted");
    output(
        command("dpkg-deb")
            .arg("--extract")
            .arg(&artifact)
            .arg(&extracted),
    )?;
    same_tree(&root.join("usr"), &extracted.join("usr"), "bin/purrdf")?;
    Ok(artifact)
}

fn rpm(
    binary: &Path,
    notices: &Path,
    version: &str,
    platform: &Platform,
    epoch: &str,
    work: &Path,
) -> io::Result<PathBuf> {
    // The package keeps separate grants for owned, inherited and runtime
    // material. Its notice inventory is not an exact linked component set.
    const LICENSE: &str = "See /usr/share/licenses/purrdf";
    let name = format!("purrdf-{version}-1.{}.rpm", platform.rpm);
    let bin = "usr/bin/purrdf";
    let root = work.join("rpm");
    let top = work.join("rpmbuild");
    assemble_tree(&root, binary, notices, bin, "usr/share/licenses/purrdf")?;
    let spec = work.join("purrdf.spec");
    fs::write(
        &spec,
        format!(
            "Name: purrdf\nVersion: {version}\nRelease: 1\nSummary: RDF 1.2 command-line toolkit\nLicense: {LICENSE}\nURL: https://github.com/Blackcat-Informatics/purrdf\nAutoReqProv: no\n%description\nParse, validate, query and transform RDF datasets.\n%install\nmkdir -p \"%{{buildroot}}\"\ncp -R -- \"$PURRDF_RPM_TREE/.\" \"%{{buildroot}}/\"\n%files\n/usr/bin/purrdf\n%license /usr/share/licenses/purrdf\n",
        ),
    )?;
    if top
        .to_str()
        .is_none_or(|path| path.contains(['%', '\n', '\r']))
    {
        return Err(Error::other(
            "RPM work directory cannot contain macro or line delimiters",
        ));
    }
    // The source executable is already a stripped release binary. Default
    // post-processing can alter it or discover dependencies from build tools.
    output(
        command("rpmbuild")
            .env("SOURCE_DATE_EPOCH", epoch)
            .env("PURRDF_RPM_TREE", &root)
            .args([
                "--target",
                platform.rpm,
                "--define",
                &format!("_topdir {}", top.display()),
            ])
            .args([
                "--define",
                "_buildhost purrdf",
                "--define",
                "use_source_date_epoch_as_buildtime 1",
                "--define",
                "clamp_mtime_to_source_date_epoch 1",
                "--define",
                "_binary_payload w9.gzdio",
                "--define",
                "__os_install_post %{nil}",
                "-bb",
            ])
            .arg(spec),
    )?;
    let artifact = work.join(platform.rpm_asset.replace("{version}", version));
    fs::rename(top.join("RPMS").join(platform.rpm).join(name), &artifact)?;
    let format = "%{NAME}\t%{VERSION}\t%{RELEASE}\t%{ARCH}\t%{LICENSE}\n";
    if output(
        command("rpm")
            .args(["-qp", "--queryformat", format])
            .arg(&artifact),
    )? != format!("purrdf\t{version}\t1\t{}\t{LICENSE}\n", platform.rpm).as_bytes()
    {
        return Err(Error::other("RPM package metadata changed"));
    }
    let requires = output(command("rpm").args(["-qp", "--requires"]).arg(&artifact))?;
    if String::from_utf8_lossy(&requires)
        .lines()
        .any(|name| !name.starts_with("rpmlib("))
    {
        return Err(Error::other("static RPM declares a runtime dependency"));
    }
    let cpio = work.join("rpm.cpio");
    output(
        command("rpm2cpio")
            .arg(&artifact)
            .stdout(File::create(&cpio)?),
    )?;
    let extracted = work.join("rpm-extracted");
    fs::create_dir(&extracted)?;
    output(
        command("cpio")
            .args([
                "-id",
                "--quiet",
                "--no-absolute-filenames",
                "--no-preserve-owner",
            ])
            .current_dir(&extracted)
            .stdin(File::open(cpio)?),
    )?;
    same_tree(&root, &extracted, bin)?;
    Ok(artifact)
}

fn bzip(
    binary: &Path,
    notices: &Path,
    version: &str,
    platform: &Platform,
    epoch: &str,
    work: &Path,
) -> io::Result<[PathBuf; 2]> {
    let name = platform.tar_asset.replace("{version}", version);
    let stem = name
        .strip_suffix(".tar.bz2")
        .ok_or_else(|| Error::other("invalid tar asset suffix"))?;
    let archive = work.join(&name);
    let root = work.join(stem);
    let bin = "bin/purrdf";
    assemble_tree(&root, binary, notices, bin, "licenses")?;
    output(
        command("tar")
            .args([
                "--sort=name",
                "--owner=0",
                "--group=0",
                "--numeric-owner",
                "--format=gnu",
                &format!("--mtime=@{epoch}"),
                "-cjf",
            ])
            .arg(&archive)
            .arg("-C")
            .arg(work)
            .arg(stem),
    )?;
    let extracted = work.join("tar-extracted");
    fs::create_dir(&extracted)?;
    output(
        command("tar")
            .args(["--no-same-owner", "-xjf"])
            .arg(&archive)
            .arg("-C")
            .arg(&extracted),
    )?;
    same_tree(&root, &extracted.join(stem), bin)?;
    let bz2 = work.join(platform.flat_asset.replace("{version}", version));
    output(
        command("bzip2")
            .args(["-9c", "--"])
            .arg(binary)
            .stdout(File::create(&bz2)?),
    )?;
    let decoded = work.join("bz2-decoded");
    output(
        command("bzip2")
            .args(["-dc", "--"])
            .arg(&bz2)
            .stdout(File::create(&decoded)?),
    )?;
    output(command("cmp").arg(binary).arg(decoded))?;
    Ok([archive, bz2])
}

fn validate_version(version: &str) -> io::Result<()> {
    if version.split('.').count() != 3
        || !version
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return Err(Error::other(
            "package version must be a final three-part release version",
        ));
    }
    Ok(())
}

fn write_inventory(version: &str, table: &'static str, output: &mut impl Write) -> io::Result<()> {
    validate_version(version)?;
    for target in SUPPORTED_TARGETS {
        let platform = platform_from_manifest(target, version, table)?;
        for template in [
            platform.deb_asset,
            platform.rpm_asset,
            platform.tar_asset,
            platform.flat_asset,
        ] {
            writeln!(output, "dist/{}", template.replace("{version}", version))?;
        }
    }
    Ok(())
}

fn main() -> io::Result<()> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    if let [flag, version] = args.as_slice()
        && flag == "--inventory"
    {
        return write_inventory(version, PLATFORM_TABLE, &mut io::stdout().lock());
    }
    let [version, target, binary, notices, dist, epoch] = args.as_slice() else {
        return Err(Error::other(
            "usage: package-release-cli VERSION TARGET BINARY NOTICES NEW_DIST SOURCE_DATE_EPOCH or package-release-cli --inventory VERSION",
        ));
    };
    validate_version(version)?;
    if epoch.parse::<u32>().is_err() {
        return Err(Error::other(
            "source timestamp must be an unsigned 32-bit Unix timestamp",
        ));
    }
    let platform = platform_from_manifest(target, version, PLATFORM_TABLE)?;
    let binary = fs::canonicalize(binary)?;
    let notices = fs::canonicalize(notices)?;
    for notice in ["inventory.json", "runtime/inventory.json", "musl/COPYRIGHT"] {
        let required = notices.join(notice);
        if !required.is_file() || fs::metadata(&required)?.len() == 0 {
            return Err(Error::other(format!(
                "missing or empty notice {required:?}"
            )));
        }
    }
    verify_notices(&notices)?;
    verify_cli(&binary, version, &platform)?;
    fs::create_dir(dist)?;
    let dist = fs::canonicalize(dist)?;
    let work = dist.join("audit");
    fs::create_dir(&work)?;
    let deb = deb(&binary, &notices, version, &platform, epoch, &work)?;
    let rpm = rpm(&binary, &notices, version, &platform, epoch, &work)?;
    let [tar, bz2] = bzip(&binary, &notices, version, &platform, epoch, &work)?;
    for artifact in [deb, rpm, tar, bz2] {
        let name = artifact
            .file_name()
            .ok_or_else(|| Error::other("missing package name"))?;
        fs::rename(&artifact, dist.join(name))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_inventory_includes_the_final_row_without_a_line_ending() {
        let mut expected = Vec::new();
        write_inventory("5.1.2", PLATFORM_TABLE, &mut expected).unwrap();

        let mut recovered = Vec::new();
        let unterminated = PLATFORM_TABLE.trim_end_matches(['\r', '\n']);
        write_inventory("5.1.2", unterminated, &mut recovered).unwrap();
        assert_eq!(recovered, expected);
        assert_eq!(std::str::from_utf8(&recovered).unwrap().lines().count(), 8);
    }

    #[test]
    fn malformed_second_architecture_blocks_even_first_architecture_assembly() {
        let manifest = include_str!("release-cli-platforms.tsv");
        let target = "x86_64-unknown-linux-musl";
        assert!(platform_from_manifest(target, "5.1.2", manifest).is_ok());
        let (incomplete, _) = manifest
            .trim_end()
            .rsplit_once('\t')
            .expect("flat asset field");
        let error = platform_from_manifest(target, "5.1.2", incomplete)
            .err()
            .expect("incomplete second architecture must block assembly");
        assert!(
            error
                .to_string()
                .contains("invalid CLI release inventory row")
        );
    }

    #[test]
    fn an_expanded_name_collision_blocks_inventory_for_the_requested_version() {
        let table = concat!(
            "x86_64-unknown-linux-musl\tamd64\tx86_64\tX86-64\tpurrdf-{version}-amd64.deb\tpurrdf-{version}-x86_64.rpm\tpurrdf-{version}-x86_64.tar.bz2\tpurrdf-{version}-5.1.2.bz2\n",
            "aarch64-unknown-linux-musl\tarm64\taarch64\tAArch64\tpurrdf-{version}-arm64.deb\tpurrdf-{version}-aarch64.rpm\tpurrdf-{version}-aarch64.tar.bz2\tpurrdf-5.1.2-{version}.bz2\n",
        );
        let mut output = Vec::new();
        let error = write_inventory("5.1.2", table, &mut output).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("invalid CLI release inventory row 2")
        );
        assert!(output.is_empty());
        write_inventory("5.1.3", table, &mut output).unwrap();
        assert_eq!(std::str::from_utf8(&output).unwrap().lines().count(), 8);
    }
}
