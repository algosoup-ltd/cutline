use cutline_core::adapter_contract::ExecSpec;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Instant;

#[derive(Debug)]
pub struct ExecOutcome {
    pub exit_code: i32,
    pub duration_ms: u64,
}

/// Executes adapter-emitted `ExecSpec` commands sequentially, streaming live output to the terminal.
pub fn execute_specs(repo_root: &Path, specs: &[ExecSpec]) -> Result<ExecOutcome, String> {
    let started = Instant::now();
    for spec in specs {
        let cwd = if spec.working_dir.is_root_marker() {
            repo_root.to_path_buf()
        } else {
            repo_root.join(spec.working_dir.to_path_buf())
        };

        eprintln!(
            "[cutline] running ({}/{}): {} {}",
            spec.adapter_id,
            spec.package_id,
            spec.program,
            spec.args.join(" ")
        );

        let mut cmd = Command::new(&spec.program);
        cmd.current_dir(&cwd)
            .args(&spec.args)
            .envs(&spec.env)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());

        let status = cmd.status().map_err(|err| {
            format!(
                "failed spawning '{}' in {}: {err}",
                spec.program,
                cwd.display()
            )
        })?;

        if !status.success() {
            return Ok(ExecOutcome {
                exit_code: status.code().unwrap_or(1),
                duration_ms: started.elapsed().as_millis() as u64,
            });
        }
    }

    Ok(ExecOutcome {
        exit_code: 0,
        duration_ms: started.elapsed().as_millis() as u64,
    })
}
