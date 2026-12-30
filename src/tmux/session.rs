#[derive(Debug, Clone)]
pub struct Session {
    pub name: String,
    pub attached: bool,
    pub pane_pid: u32,
}

impl Session {
    pub fn new(name: String, attached: bool, pane_pid: u32) -> Self {
        Self {
            name,
            attached,
            pane_pid,
        }
    }
}
