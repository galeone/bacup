// Copyright 2022-2026 Paolo Galeone <nessuno@nerdz.eu>
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::collections::HashMap;
use std::env;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use std::string::String;

use bacup::backup::{report_startup_failure, Backup, StartupTarget};
use bacup::config::{BackupConfig, Config, ZfsConfig};

use bacup::remotes::aws::AwsBucket;
use bacup::remotes::git::Git;
use bacup::remotes::localhost::Localhost;
use bacup::remotes::ssh::Ssh;

use bacup::remotes::remote::Remote;

use bacup::services::docker::Docker;
use bacup::services::folders::{parse_duration, Folder};
use bacup::services::postgresql::PostgreSql;
use bacup::services::service::Service;

use bacup::services::zfs::required_keep_last;
use bacup::services::zfs::Zfs;
use log::*;
use structopt::StructOpt;

use tokio_cron_scheduler::JobScheduler;

#[derive(StructOpt, Debug)]
#[structopt()]
struct Opt {
    /// Silence all output
    #[structopt(short = "q", long = "quiet")]
    quiet: bool,
    /// Verbose mode (-v, -vv, -vvv, etc)
    #[structopt(short = "v", long = "verbose", parse(from_occurrences))]
    verbose: usize,
}

/// Returns a message if a zfs backup's keep_last is too small to keep a
/// restorable snapshot chain.
fn check_zfs_keep_last(
    backup_name: &str,
    backup: &BackupConfig,
    zfs: &Option<HashMap<String, ZfsConfig>>,
) -> Result<(), String> {
    let Some(service_name) = backup.what.strip_prefix("zfs.") else {
        return Ok(());
    };
    let Some(configs) = zfs else {
        return Ok(());
    };
    let Some(zfs_config) = configs.get(service_name) else {
        return Ok(());
    };
    let Some(full_when) = &zfs_config.full_when else {
        return Ok(());
    };
    let required = required_keep_last(&backup.when, full_when)
        .map_err(|error| format!("Backup {backup_name}: {error}"))?;
    if let Some(keep_last) = backup.keep_last {
        if keep_last < required {
            return Err(format!(
                "Backup {backup_name}: keep_last {keep_last} is too small for zfs service {service_name} (full_when '{full_when}'): the remote must keep at least {required} latest snapshots to stay restorable. Raise keep_last or remove it."
            ));
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), i32> {
    let opt = Opt::from_args();
    stderrlog::new()
        //.modules(vec![module_path!(), "bacup"])
        .quiet(opt.quiet)
        .verbosity(opt.verbose)
        .timestamp(stderrlog::Timestamp::Second)
        .init()
        .unwrap();

    let path = match env::var("CONF_FILE") {
        Ok(x) => x,
        Err(_) => "config.toml".to_string(),
    };

    let path = Path::new(&path);

    if !path.exists() {
        error!("The configuration file {:?} doesn't exist.", path);
        return Err(-1);
    }

    let config = match Config::new(path).await {
        Ok(config) => config,
        Err(error) => {
            error!("Config error: {}", error);
            return Err(-1);
        }
    };

    // From here on the config is loaded, so a startup error can be sent
    // to every backup's ping_url: the checks go down at once instead of
    // when the next heartbeat is late.
    let startup_targets = StartupTarget::from_config(&config.backup);
    let _scheduler = match start(config).await {
        Ok(scheduler) => scheduler,
        Err(message) => {
            error!("{}", message);
            report_startup_failure(&startup_targets, &message).await;
            return Err(-1);
        }
    };

    use tokio::time::Duration;
    loop {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Waits between the attempts to reach a remote at startup, about 2 minutes
/// in all: at boot the network can be up before DNS answers.
const STARTUP_RETRY_DELAYS: [Duration; 8] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(15),
    Duration::from_secs(30),
    Duration::from_secs(30),
    Duration::from_secs(30),
];

/// Configures remotes, services and backups, and starts the scheduler.
/// Returns the error message of the first thing that can't be set up.
async fn start(config: Config) -> Result<JobScheduler, String> {
    let mut remotes: HashMap<String, Box<dyn Remote + Send + Sync>> = HashMap::new();

    match config.aws {
        Some(aws) => {
            for (bucket_name, bucket_config) in aws {
                match AwsBucket::new_with_retry(bucket_config, &bucket_name, &STARTUP_RETRY_DELAYS)
                    .await
                {
                    Ok(remote) => {
                        remotes.insert(format!("aws.{}", bucket_name), Box::new(remote));
                        info!("Remote aws.{} configured", bucket_name);
                    }
                    Err(error) => {
                        return Err(format!(
                            "Failed to configure remote aws.{}: {:?}",
                            bucket_name, error
                        ));
                    }
                }
            }
        }
        None => warn!("No AWS cloud configured."),
    }

    match config.ssh {
        Some(host) => {
            for (hostname, config) in host {
                match Ssh::new(config, &hostname).await {
                    Ok(remote) => {
                        remotes.insert(format!("ssh.{}", hostname), Box::new(remote));
                        info!("Remote ssh.{} configured", hostname);
                    }
                    Err(error) => {
                        return Err(format!(
                            "Failed to configure remote ssh.{}: {}",
                            hostname, error
                        ));
                    }
                }
            }
        }
        None => warn!("No Ssh remotes configured."),
    }

    match config.localhost {
        Some(host) => {
            for (name, config) in host {
                match Localhost::new(config, &name) {
                    Ok(remote) => {
                        remotes.insert(format!("localhost.{}", name), Box::new(remote));
                        info!("Remote localhost.{} configured", name);
                    }
                    Err(error) => {
                        return Err(format!(
                            "Failed to configure remote localhost.{}: {}",
                            name, error
                        ));
                    }
                }
            }
        }
        None => warn!("No localhost remotes configured."),
    }

    match config.git {
        Some(host) => {
            for (name, config) in host {
                match Git::new(config, &name).await {
                    Ok(remote) => {
                        remotes.insert(format!("git.{}", name), Box::new(remote));
                        info!("Remote git.{} configured", name);
                    }
                    Err(error) => {
                        return Err(format!(
                            "Failed to configure remote git.{}: {}",
                            name, error
                        ));
                    }
                }
            }
        }
        None => warn!("No Git remotes configured."),
    }

    // ZFS full + incremental backups are only restorable if the remote keeps
    // a complete chain (a full and its incrementals), so refuse to start
    // when keep_last would prune away older fulls.
    for (backup_name, backup_config) in &config.backup {
        check_zfs_keep_last(backup_name, backup_config, &config.zfs)?;
    }

    let mut services: HashMap<String, Box<dyn Service + Send + Sync>> = HashMap::new();
    match config.folders {
        Some(folders) => {
            for (location_name, folder) in folders {
                let key = format!("folders.{}", location_name);
                let max_age = match folder.max_age.as_deref().map(parse_duration) {
                    None => None,
                    Some(Ok(max_age)) => Some(max_age),
                    Some(Err(error)) => {
                        return Err(format!(
                            "Failed to configure service folders.{}: max_age: {}",
                            location_name, error
                        ));
                    }
                };
                match Folder::new(&folder.pattern).await {
                    Ok(service) => {
                        services.insert(key, Box::new(service.with_max_age(max_age)));
                    }
                    Err(error) => {
                        return Err(format!(
                            "Failed to configure service folders.{}: {}",
                            location_name, error
                        ));
                    }
                }
            }
        }
        None => warn!("No folders to backup."),
    }
    match config.postgres {
        Some(postgres) => {
            for (service_name, instance_config) in postgres {
                let key = format!("postgres.{}", service_name);
                match PostgreSql::new(instance_config, &service_name).await {
                    Ok(service) => {
                        services.insert(key, Box::new(service));
                    }
                    Err(error) => {
                        return Err(format!(
                            "Failed to configure service postgres.{}: {}",
                            service_name, error
                        ));
                    }
                }
            }
        }
        None => warn!("No PostgreSql to backup."),
    }
    match config.docker {
        Some(docker) => {
            for (service_name, instance_config) in docker {
                let key = format!("docker.{}", service_name);
                match Docker::new(instance_config, &service_name).await {
                    Ok(service) => {
                        services.insert(key, Box::new(service));
                    }
                    Err(error) => {
                        return Err(format!(
                            "Failed to configure service docker.{}: {}",
                            service_name, error
                        ));
                    }
                }
            }
        }
        None => warn!("No Docker to backup."),
    }

    let mut zfs_compression: HashMap<String, String> = HashMap::new();
    match config.zfs {
        Some(zfs) => {
            for (service_name, instance_config) in zfs {
                let key = format!("zfs.{}", service_name);
                match Zfs::new(&instance_config, &service_name).await {
                    Ok(service) => {
                        zfs_compression.insert(service_name, service.compression().to_string());
                        services.insert(key, Box::new(service));
                    }

                    Err(error) => {
                        return Err(format!(
                            "Failed to configure service zfs.{}: {}",
                            service_name, error
                        ));
                    }
                }
            }
        }
        None => warn!("No Zfs to backup."),
    }

    let mut backup: HashMap<String, Arc<Backup>> = HashMap::new();
    for (backup_name, config) in config.backup {
        if !services.contains_key(&config.what) {
            return Err(format!(
                "Backup {}. Invalid what: {}, not available in the configured services: {:?}",
                backup_name,
                config.what,
                services.keys()
            ));
        }

        if !remotes.contains_key(&config.r#where) {
            return Err(format!(
                "Backup {}. Invalid where: {}, not available in the configured remotes: {:?}",
                backup_name,
                config.r#where,
                remotes.keys()
            ));
        }

        let backup_entry = match Backup::new(
            &backup_name,
            dyn_clone::clone_box(&*remotes[&config.r#where]),
            dyn_clone::clone_box(&*services[&config.what]),
            &config,
        )
        .await
        {
            Ok(backup) => Arc::new(backup),
            Err(error) => {
                return Err(format!(
                    "Failed to configure backup {}: {}",
                    backup_name, error
                ));
            }
        };
        backup.insert(backup_name.clone(), backup_entry);
        // The dump is produced with `zfs send -c -L`: on a compressed dataset
        // the stream is already compressed, so gzip at upload is wasted CPU.
        if let Some(compression) = config
            .what
            .strip_prefix("zfs.")
            .and_then(|service_name| zfs_compression.get(service_name))
            .filter(|compression| **compression != "off")
        {
            if config.compress {
                warn!(
                    "Backup {}: dataset is compressed ({compression}) but compress = true: gzip wastes CPU without size gain, consider compress = false",
                    backup_name
                );
            } else {
                info!(
                    "Backup {}: dataset is compressed ({compression}): compress = false is the right choice",
                    backup_name
                );
            }
        }

        info!("Backup {} -> {} configured", config.what, config.r#where);
    }

    let Ok(mut scheduler) = JobScheduler::new().await else {
        return Err("Unable to create the job scheduler".to_string());
    };
    // scheduler.shutdown_on_ctrl_c();

    for (name, job) in backup {
        let Some(upcoming) = job.schedule.next() else {
            return Err(format!("Backup {}: no upcoming run in schedule", name));
        };
        let res = job.schedule(&mut scheduler).await;

        match res {
            Err(error) => {
                return Err(format!("Error during scheduling: {:?}", error));
            }
            Ok(uuid) => info!(
                "Successfully scheduled {} ({}). Next run: {}",
                name, uuid, upcoming
            ),
        }
    }

    if scheduler.start().await.is_err() {
        return Err("Unable to start the scheduler".to_string());
    }
    Ok(scheduler)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn backup(what: &str, when: &str, keep_last: Option<u32>) -> BackupConfig {
        BackupConfig {
            what: what.to_string(),
            r#where: "localhost.test".to_string(),
            when: when.to_string(),
            remote_path: "/backups".to_string(),
            compress: false,
            keep_last,
            ping_url: None,
        }
    }

    fn zfs(full_when: Option<&str>) -> Option<HashMap<String, ZfsConfig>> {
        let mut configs = HashMap::new();
        configs.insert(
            "pool".to_string(),
            ZfsConfig {
                dataset: "tank".to_string(),
                snapshot_name: "snap".to_string(),
                full_when: full_when.map(String::from),
            },
        );
        Some(configs)
    }

    #[test]
    fn keep_last_too_small_refuses_to_start() {
        let b = backup("zfs.pool", "daily 01:00", Some(7));
        let err = check_zfs_keep_last("db", &b, &zfs(Some("monthly 1 01:00"))).unwrap_err();
        assert!(err.contains("keep_last 7 is too small"), "{}", err);
        assert!(err.contains("at least 31"), "{}", err);
    }

    #[test]
    fn keep_last_sufficient_starts() {
        for keep_last in [31u32, 32] {
            let b = backup("zfs.pool", "daily 01:00", Some(keep_last));
            assert!(check_zfs_keep_last("db", &b, &zfs(Some("monthly 1 01:00"))).is_ok());
        }
    }

    #[test]
    fn no_keep_last_never_refuses() {
        let b = backup("zfs.pool", "daily 01:00", None);
        assert!(check_zfs_keep_last("db", &b, &zfs(Some("monthly 1 01:00"))).is_ok());
    }

    #[test]
    fn no_full_when_never_refuses() {
        let b = backup("zfs.pool", "daily 01:00", Some(1));
        assert!(check_zfs_keep_last("db", &b, &zfs(None)).is_ok());
    }

    #[test]
    fn non_zfs_service_is_ignored() {
        let b = backup("folders.home", "daily 01:00", Some(1));
        assert!(check_zfs_keep_last("home", &b, &zfs(Some("monthly 1 01:00"))).is_ok());
    }

    #[test]
    fn invalid_full_when_refuses() {
        let b = backup("zfs.pool", "daily 01:00", Some(100));
        assert!(check_zfs_keep_last("db", &b, &zfs(Some("nonsense"))).is_err());
    }
}
