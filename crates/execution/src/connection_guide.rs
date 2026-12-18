use crate::{EntryKind, LocalExecutor, Result};
use aros_protocol::{ComputeTarget, NetworkConnection, NetworkConnectionState};

const GUIDE_PATH: &str = "System/connections/README.md";

impl LocalExecutor {
    pub fn publish_connection_guide(
        &self,
        networks: &[NetworkConnection],
        computers: &[ComputeTarget],
        current_network_connection_id: Option<&str>,
    ) -> Result<()> {
        let guide = connection_guide(networks, computers, current_network_connection_id);
        let entry = self.workspace.bind_entry(GUIDE_PATH, true)?;
        if entry.kind()? == Some(EntryKind::File) && entry.read()? == guide.as_bytes() {
            return Ok(());
        }
        entry.write(guide.as_bytes())
    }
}

fn connection_guide(
    networks: &[NetworkConnection],
    computers: &[ComputeTarget],
    current_network_connection_id: Option<&str>,
) -> String {
    let mut guide = String::from(
        "# Connections\n\n\
         Manage your networks and computers in **Extensions → Connections**. \
         This guide is generated from those settings.\n\n\
         ## Local tools\n\n\
         Local `shell` and `job` commands use your current network, shared across Sessions. \
         New commands use the current selection; existing jobs keep their original connection.\n\n",
    );
    guide.push_str(&format!(
        "Current network: {}.\n\n",
        network_name(networks, current_network_connection_id)
    ));
    if !networks.is_empty() {
        guide.push_str(
            "| Network | Connection ID | Last reported client state |\n| --- | --- | --- |\n",
        );
        for network in networks {
            guide.push_str(&format!(
                "| {} | {} | {} |\n",
                text(&network.label),
                text(&network.connection_id),
                match network.state {
                    NetworkConnectionState::AuthenticationRequired =>
                        "client ready; sign in if needed",
                    state => state.as_str(),
                },
            ));
        }
        guide.push('\n');
    }
    guide.push_str("## Remote computers\n\n");
    if computers.is_empty() {
        guide.push_str(
            "No remote computers saved. Add a computer in **Extensions → Connections**.\n",
        );
        return guide;
    }
    guide.push_str(
        "| Computer | backend_id | Remote workspace | Saved network | Last reported state |\n\
         | --- | --- | --- | --- | --- |\n",
    );
    for computer in computers {
        guide.push_str(&format!(
            "| {} | {} | {} | {} | {} |\n",
            text(&computer.target.label),
            text(&computer.backend_id),
            text(&computer.target.workspace_root),
            computer
                .target
                .network_connection_id
                .as_deref()
                .map_or_else(|| "—".into(), |id| network_name(networks, Some(id)),),
            computer.state.as_str(),
        ));
    }
    guide.push_str(
        "\nUse a computer's `backend_id` with `shell` or `job(action=\"start\")`. \
         Its saved network and login settings are reused. \
         `job(action=\"backends\")` lists the execution choices.\n\n\
         ```text\n\
         shell(command=[\"pwd\"], backend_id=\"<backend_id>\", cwd=\".\")\n\
         job(action=\"start\", command=[\"python3\", \"analyze.py\"], backend_id=\"<backend_id>\", cwd=\".\")\n\
         job(action=\"status\", execution_id=\"<returned execution_id>\")\n\
         job(action=\"output\", execution_id=\"<returned execution_id>\")\n\
         ```\n\n\
         Keep the returned `execution_id` to observe the same job. \
         `status=\"completed\"` with `exit_code=0` means the command finished successfully.\n\n\
         ## Files\n\n\
         Local files stay in your research space. Remote `cwd` and file `path` are relative \
         to the selected computer's remote workspace above. Local `local_path` is relative \
         to your current research directory. Transfer inputs and results explicitly:\n\n\
         ```text\n\
         files(action=\"upload\", backend_id=\"<backend_id>\", local_path=\"scripts/analyze.py\", path=\"analyze.py\")\n\
         files(action=\"download\", backend_id=\"<backend_id>\", path=\"result.json\", local_path=\"data/result.json\")\n\
         ```\n\n\
         For results from an existing job, use its `execution_id` instead of `backend_id` \
         to retain the original computer and connection after settings change:\n\n\
         ```text\n\
         files(action=\"download\", execution_id=\"<returned execution_id>\", path=\"result.json\", local_path=\"data/result.json\")\n\
         ```\n",
    );
    guide
}

fn network_name(networks: &[NetworkConnection], id: Option<&str>) -> String {
    match id {
        Some(id) => match networks.iter().find(|network| network.connection_id == id) {
            Some(network) => format!("{} ({})", text(&network.label), text(id)),
            None => text(id),
        },
        None => "Default network".into(),
    }
}

fn text(value: &str) -> String {
    value.chars().fold(String::new(), |mut output, character| {
        match character {
            '\r' | '\n' | '\t' => output.push(' '),
            '\\' | '|' | '`' | '*' | '_' | '[' | ']' | '<' | '>' => {
                output.push('\\');
                output.push(character);
            }
            _ => output.push(character),
        }
        output
    })
}
