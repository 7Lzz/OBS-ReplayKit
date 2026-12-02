// the defaults the installer prefs give the microphone; the endpoints themselves are read through AudioEndpoints in shared/
use replaykit_shared::values::DEFAULT_MIC_DEVICE_ID;

// literal string obs uses for "follow the system defualt device".
pub const DEFAULT_DEVICE_ID: &str = DEFAULT_MIC_DEVICE_ID;
pub const DEFAULT_DEVICE_NAME: &str = "Default (system)";
