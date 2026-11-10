use super::Result;

pub trait AxBridge {
    fn snapshot(&mut self, window: Option<&str>) -> Result<String>;
    fn action(&mut self, reference: &str, action: &str, text: Option<&str>) -> Result<()>;
    fn wait_text(&mut self, text: &str, timeout_ms: u64) -> Result<()>;
}
