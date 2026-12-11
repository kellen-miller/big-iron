//! A machine's settings, read from the kernel command line inside a virtual machine or from
//! program arguments outside one.

use std::ffi::OsString;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use big_iron_identity::{JoinAddress, KeyDigest, is_operator_name};
use big_iron_mainframe::{InvalidInfo, OperatorGrant};
use clap::Parser;
use clap::error::ErrorKind;

/// The port every machine listens on.
pub const MACHINE_PORT: u16 = 7443;

const DEFAULT_NAME: &str = "machine";

/// One network interface to configure, found by its hardware address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterfaceConfig {
    pub hardware_address: [u8; 6],
    pub address: Ipv4Addr,
    pub prefix_length: u8,
    pub gateway: Option<Ipv4Addr>,
}

/// Everything a machine needs to know before it starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineConfig {
    pub name: String,
    pub listen: SocketAddr,
    pub advertise: Option<SocketAddr>,
    pub found: bool,
    pub join: Option<JoinAddress>,
    /// The first operator, named only by the machine that founds the mainframe.
    pub operator: Option<OperatorGrant>,
    pub interfaces: Vec<InterfaceConfig>,
}

/// A kernel command line that cannot be turned into a [`MachineConfig`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    #[error("unknown setting `{word}`")]
    UnknownSetting { word: String },
    #[error("setting `{word}` is given more than once")]
    Repeated { word: String },
    #[error("malformed setting `{word}`: {reason}")]
    Malformed { word: String, reason: String },
    #[error("setting `{word}` uses an IPv6 address; only IPv4 is supported")]
    Ipv6Unsupported { word: String },
    #[error("the kernel command line has no `bi.net` setting")]
    MissingNetwork,
    #[error("`found` and `join` cannot both be given: a machine founds a mainframe or joins one")]
    FoundAndJoin,
    #[error(
        "`found` is given without `operator`: a mainframe founded without an operator key could never be managed"
    )]
    FoundWithoutOperator,
    #[error("`operator` is given without `found`: only the founder names the first operator")]
    OperatorWithoutFound,
    /// This machine's own details, such as its name, break the rule the mainframe applies.
    #[error("the mainframe would refuse this machine's details: {0}")]
    Details(InvalidInfo),
}

/// Program arguments for running a machine outside a virtual machine.
#[derive(Debug, Parser)]
#[command(name = "big-iron", about = "Run a big-iron machine")]
struct Arguments {
    /// The machine's name.
    #[arg(long, default_value = DEFAULT_NAME)]
    name: String,
    /// The address to listen on.
    #[arg(long, default_value_t = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), MACHINE_PORT))]
    listen: SocketAddr,
    /// The address other machines use to reach this one.
    #[arg(long)]
    advertise: Option<SocketAddr>,
    /// Start a new mainframe. Requires `--operator`.
    #[arg(long)]
    found: bool,
    /// The first operator of a new mainframe: `<name>:<key fingerprint>`.
    #[arg(long, value_parser = parse_operator)]
    operator: Option<OperatorGrant>,
    /// Join an existing mainframe: `<authority fingerprint>@<ip:port>[,<ip:port>...]`.
    #[arg(long)]
    join: Option<JoinAddress>,
}

impl MachineConfig {
    /// Reads the `bi.` settings from a kernel command line, ignoring every other word.
    ///
    /// # Errors
    ///
    /// Returns an error naming the offending word for an unknown `bi.` setting, a repeated
    /// single-valued setting, a malformed value or an IPv6 address. Also returns an error when
    /// no `bi.net` is given, and for the combinations [`MachineConfig::check`] refuses.
    pub fn from_kernel_command_line(text: &str) -> Result<MachineConfig, ConfigError> {
        let mut settings = KernelSettings::default();

        for word in text
            .split_whitespace()
            .filter(|word| word.starts_with("bi."))
        {
            let setting = Setting::new(word);
            settings.apply(&setting)?;
        }

        settings.finish()
    }

    /// Reads settings from program arguments, for running outside a virtual machine. The first
    /// item is the program name. Interfaces are always empty.
    ///
    /// # Errors
    ///
    /// Returns clap's error for unknown, malformed or conflicting arguments, for the
    /// combinations [`MachineConfig::check`] refuses, and for `--help` and `--version`;
    /// `clap::Error::exit` prints it and exits with the right status.
    pub fn from_program_arguments<I, T>(arguments: I) -> Result<MachineConfig, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString> + Clone,
    {
        let arguments = Arguments::try_parse_from(arguments)?;
        let config = MachineConfig {
            name: arguments.name,
            listen: arguments.listen,
            advertise: arguments.advertise,
            found: arguments.found,
            join: arguments.join,
            operator: arguments.operator,
            interfaces: Vec::new(),
        };
        config
            .check()
            .map_err(|error| clap::Error::raw(ErrorKind::ArgumentConflict, format!("{error}\n")))?;
        Ok(config)
    }

    /// The rule for how a machine comes into a mainframe, the same whichever way it was
    /// configured: founding and joining exclude each other, a founder names its first operator,
    /// and only a founder does.
    ///
    /// # Errors
    ///
    /// Names the pair of settings that breaks the rule.
    pub fn check(&self) -> Result<(), ConfigError> {
        match (self.found, &self.join, &self.operator) {
            (true, Some(_), _) => Err(ConfigError::FoundAndJoin),
            (true, None, None) => Err(ConfigError::FoundWithoutOperator),
            (false, _, Some(_)) => Err(ConfigError::OperatorWithoutFound),
            _ => Ok(()),
        }
    }

    /// The address other machines should use to reach this one: the advertised address, else
    /// the first configured interface's address on the machine port, else the listen address.
    #[must_use]
    pub fn reachable_address(&self) -> SocketAddr {
        if let Some(advertise) = self.advertise {
            return advertise;
        }

        match self.interfaces.first() {
            Some(interface) => SocketAddr::from((interface.address, MACHINE_PORT)),
            None => self.listen,
        }
    }
}

/// The `bi.` settings gathered so far from a kernel command line.
#[derive(Default)]
struct KernelSettings {
    name: Option<String>,
    advertise: Option<SocketAddr>,
    found: bool,
    join: Option<JoinAddress>,
    operator: Option<OperatorGrant>,
    interfaces: Vec<InterfaceConfig>,
}

impl KernelSettings {
    /// Records one setting, routing it to the key's own rule.
    fn apply(&mut self, setting: &Setting) -> Result<(), ConfigError> {
        match setting.key {
            "bi.name" => self.set_name(setting),
            "bi.net" => self.add_interface(setting),
            "bi.advertise" => self.set_advertise(setting),
            "bi.found" => self.set_found(setting),
            "bi.join" => self.set_join(setting),
            "bi.operator" => self.set_operator(setting),
            _ => Err(ConfigError::UnknownSetting {
                word: setting.word.to_owned(),
            }),
        }
    }

    fn set_name(&mut self, setting: &Setting) -> Result<(), ConfigError> {
        let value = setting.non_empty_value()?;
        match self.name.replace(value.to_owned()) {
            Some(_) => Err(setting.repeated()),
            None => Ok(()),
        }
    }

    fn add_interface(&mut self, setting: &Setting) -> Result<(), ConfigError> {
        let interface = parse_interface(setting)?;
        self.interfaces.push(interface);
        Ok(())
    }

    fn set_advertise(&mut self, setting: &Setting) -> Result<(), ConfigError> {
        let address = setting.parse_ipv4(setting.required_value()?)?;
        match self
            .advertise
            .replace(SocketAddr::from((address, MACHINE_PORT)))
        {
            Some(_) => Err(setting.repeated()),
            None => Ok(()),
        }
    }

    fn set_found(&mut self, setting: &Setting) -> Result<(), ConfigError> {
        if setting.value.is_some() {
            return Err(setting.malformed("`bi.found` takes no value"));
        }

        if self.found {
            return Err(setting.repeated());
        }

        self.found = true;
        Ok(())
    }

    fn set_join(&mut self, setting: &Setting) -> Result<(), ConfigError> {
        let address = setting
            .required_value()?
            .parse::<JoinAddress>()
            .map_err(|error| setting.malformed(error.to_string()))?;
        match self.join.replace(address) {
            Some(_) => Err(setting.repeated()),
            None => Ok(()),
        }
    }

    fn set_operator(&mut self, setting: &Setting) -> Result<(), ConfigError> {
        let grant = parse_operator(setting.required_value()?)
            .map_err(|reason| setting.malformed(reason))?;
        match self.operator.replace(grant) {
            Some(_) => Err(setting.repeated()),
            None => Ok(()),
        }
    }

    /// Checks the settings that only make sense together and builds the configuration.
    fn finish(self) -> Result<MachineConfig, ConfigError> {
        if self.interfaces.is_empty() {
            return Err(ConfigError::MissingNetwork);
        }

        let config = MachineConfig {
            name: self.name.unwrap_or_else(|| DEFAULT_NAME.to_owned()),
            listen: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), MACHINE_PORT),
            advertise: self.advertise,
            found: self.found,
            join: self.join,
            operator: self.operator,
            interfaces: self.interfaces,
        };
        config.check()?;
        Ok(config)
    }
}

/// One `bi.` word of a kernel command line, split into its key and optional value.
struct Setting<'a> {
    word: &'a str,
    key: &'a str,
    value: Option<&'a str>,
}

impl<'a> Setting<'a> {
    fn new(word: &'a str) -> Self {
        let (key, value) = match word.split_once('=') {
            Some((key, value)) => (key, Some(value)),
            None => (word, None),
        };
        Setting { word, key, value }
    }

    fn repeated(&self) -> ConfigError {
        ConfigError::Repeated {
            word: self.word.to_owned(),
        }
    }

    fn malformed(&self, reason: impl Into<String>) -> ConfigError {
        ConfigError::Malformed {
            word: self.word.to_owned(),
            reason: reason.into(),
        }
    }

    fn required_value(&self) -> Result<&'a str, ConfigError> {
        self.value
            .ok_or_else(|| self.malformed("a value is required"))
    }

    fn non_empty_value(&self) -> Result<&'a str, ConfigError> {
        self.value
            .filter(|value| !value.is_empty())
            .ok_or_else(|| self.malformed("a value is required"))
    }

    /// Parses an IP address, rejecting IPv6 with its own error.
    fn parse_ipv4(&self, text: &str) -> Result<Ipv4Addr, ConfigError> {
        match text.parse::<IpAddr>() {
            Ok(IpAddr::V4(address)) => Ok(address),
            Ok(IpAddr::V6(_)) => Err(ConfigError::Ipv6Unsupported {
                word: self.word.to_owned(),
            }),
            Err(_) => Err(self.malformed("not an IP address")),
        }
    }
}

/// Parses `<hardware address>,<address>/<prefix length>[,<gateway>]` from one `bi.net` word.
fn parse_interface(setting: &Setting) -> Result<InterfaceConfig, ConfigError> {
    let value = setting.required_value()?;
    let parts: Vec<&str> = value.split(',').collect();
    let (hardware_text, network_text, gateway_text) = match parts.as_slice() {
        [hardware, network] => (*hardware, *network, None),
        [hardware, network, gateway] => (*hardware, *network, Some(*gateway)),
        _ => {
            return Err(setting
                .malformed("expected <hardware address>,<address>/<prefix length>[,<gateway>]"));
        }
    };

    let hardware_address = parse_hardware_address(setting, hardware_text)?;
    let (address_text, prefix_text) = network_text
        .split_once('/')
        .ok_or_else(|| setting.malformed("expected <address>/<prefix length>"))?;
    let address = setting.parse_ipv4(address_text)?;
    let prefix_length = prefix_text
        .parse::<u8>()
        .ok()
        .filter(|prefix_length| *prefix_length <= 32)
        .ok_or_else(|| setting.malformed("the prefix length is a number from 0 to 32"))?;
    let gateway = gateway_text
        .map(|text| setting.parse_ipv4(text))
        .transpose()?;

    Ok(InterfaceConfig {
        hardware_address,
        address,
        prefix_length,
        gateway,
    })
}

/// Parses `<operator name>:<key fingerprint>`, the value of `bi.operator` and `--operator`. The
/// error is the reason, for the caller to attach to the setting it came from.
fn parse_operator(text: &str) -> Result<OperatorGrant, String> {
    let (name, key) = text
        .split_once(':')
        .ok_or("expected <operator name>:<key fingerprint>")?;
    if !is_operator_name(name) {
        return Err(
            "an operator name must be 1 to 64 ASCII letters, digits, '-' or '_'".to_owned(),
        );
    }

    let key = key
        .parse::<KeyDigest>()
        .map_err(|error| error.to_string())?;
    Ok(OperatorGrant {
        name: name.to_owned(),
        key,
    })
}

/// Parses six colon-separated two-digit hexadecimal octets.
fn parse_hardware_address(setting: &Setting, text: &str) -> Result<[u8; 6], ConfigError> {
    const OCTET_REASON: &str = "each hardware address octet is two hexadecimal digits";

    let mut hardware_address = [0_u8; 6];
    let octets: Vec<&str> = text.split(':').collect();
    if octets.len() != hardware_address.len() {
        return Err(setting.malformed("a hardware address has six octets separated by `:`"));
    }

    for (byte, octet) in hardware_address.iter_mut().zip(octets) {
        if octet.len() != 2 {
            return Err(setting.malformed(OCTET_REASON));
        }

        *byte = u8::from_str_radix(octet, 16).map_err(|_| setting.malformed(OCTET_REASON))?;
    }

    Ok(hardware_address)
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    use big_iron_mainframe::OperatorGrant;

    use super::{ConfigError, InterfaceConfig, MachineConfig};

    const NET_1: &str = "bi.net=52:54:00:00:01:01,10.0.2.15/24,10.0.2.2";
    const FINGERPRINT: &str = "3f9a000000000000000000000000000000000000000000000000000000000000";
    const OPERATOR: &str =
        "bi.operator=ada:00000000000000000000000000000000000000000000000000000000000000aa";

    fn ipv4(a: u8, b: u8, c: u8, d: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(a, b, c, d))
    }

    #[test]
    fn reads_a_full_line_mixed_with_kernel_words() {
        let line = format!(
            "console=ttyAMA0 quiet bi.name=machine-1 {NET_1} root=/dev/ram0 bi.advertise=10.10.0.1 bi.found {OPERATOR} panic=-1\n"
        );
        let config = MachineConfig::from_kernel_command_line(&line).unwrap();
        assert_eq!(
            config,
            MachineConfig {
                name: "machine-1".to_owned(),
                listen: SocketAddr::new(ipv4(0, 0, 0, 0), 7443),
                advertise: Some(SocketAddr::new(ipv4(10, 10, 0, 1), 7443)),
                found: true,
                join: None,
                operator: Some(OperatorGrant {
                    name: "ada".to_owned(),
                    key: "00000000000000000000000000000000000000000000000000000000000000aa"
                        .parse()
                        .unwrap(),
                }),
                interfaces: vec![InterfaceConfig {
                    hardware_address: [0x52, 0x54, 0x00, 0x00, 0x01, 0x01],
                    address: Ipv4Addr::new(10, 0, 2, 15),
                    prefix_length: 24,
                    gateway: Some(Ipv4Addr::new(10, 0, 2, 2)),
                }],
            }
        );
        assert_eq!(
            config.reachable_address(),
            SocketAddr::new(ipv4(10, 10, 0, 1), 7443)
        );
    }

    #[test]
    fn reads_two_interfaces_in_order() {
        let line = format!(
            "{NET_1} bi.net=52:54:00:00:02:0a,192.168.7.3/16 bi.join={FINGERPRINT}@10.10.0.1:7443"
        );
        let config = MachineConfig::from_kernel_command_line(&line).unwrap();
        assert_eq!(config.name, "machine");
        assert_eq!(
            config.join.as_ref().map(ToString::to_string),
            Some(format!("{FINGERPRINT}@10.10.0.1:7443"))
        );
        assert_eq!(config.interfaces.len(), 2);
        assert_eq!(
            config.interfaces[1].hardware_address,
            [0x52, 0x54, 0x00, 0x00, 0x02, 0x0a]
        );
        assert_eq!(config.interfaces[1].address, Ipv4Addr::new(192, 168, 7, 3));
        assert_eq!(config.interfaces[1].prefix_length, 16);
        assert_eq!(config.interfaces[1].gateway, None);
        assert_eq!(
            config.reachable_address(),
            SocketAddr::new(ipv4(10, 0, 2, 15), 7443)
        );
    }

    #[test]
    fn requires_a_network() {
        let result = MachineConfig::from_kernel_command_line("console=ttyS0 bi.name=a bi.found");
        assert_eq!(result, Err(ConfigError::MissingNetwork));
    }

    #[test]
    fn rejects_an_unknown_setting() {
        let result = MachineConfig::from_kernel_command_line(&format!("{NET_1} bi.colour=blue"));
        assert_eq!(
            result,
            Err(ConfigError::UnknownSetting {
                word: "bi.colour=blue".to_owned()
            })
        );
    }

    #[test]
    fn rejects_a_bad_hardware_address() {
        let word = "bi.net=52:54:00:00:01,10.0.2.15/24";
        let error = MachineConfig::from_kernel_command_line(word).unwrap_err();
        assert!(matches!(&error, ConfigError::Malformed { word: named, .. } if named == word));
        assert!(error.to_string().contains(word));

        let word = "bi.net=52:54:00:00:01:zz,10.0.2.15/24";
        let error = MachineConfig::from_kernel_command_line(word).unwrap_err();
        assert!(matches!(&error, ConfigError::Malformed { word: named, .. } if named == word));
    }

    #[test]
    fn rejects_a_bad_prefix() {
        let word = "bi.net=52:54:00:00:01:01,10.0.2.15/33";
        let error = MachineConfig::from_kernel_command_line(word).unwrap_err();
        assert!(matches!(&error, ConfigError::Malformed { word: named, .. } if named == word));
    }

    #[test]
    fn rejects_a_repeated_name() {
        let result =
            MachineConfig::from_kernel_command_line(&format!("bi.name=a {NET_1} bi.name=b"));
        assert_eq!(
            result,
            Err(ConfigError::Repeated {
                word: "bi.name=b".to_owned()
            })
        );
    }

    #[test]
    fn rejects_ipv6() {
        let word = "bi.net=52:54:00:00:01:01,fd00::2/64";
        let result = MachineConfig::from_kernel_command_line(word);
        assert_eq!(
            result,
            Err(ConfigError::Ipv6Unsupported {
                word: word.to_owned()
            })
        );
    }

    #[test]
    fn accepts_found_with_an_operator() {
        let config =
            MachineConfig::from_kernel_command_line(&format!("{NET_1} bi.found {OPERATOR}"))
                .unwrap();
        assert!(config.found);
        assert_eq!(config.join, None);
        assert_eq!(
            config.operator.map(|grant| grant.name),
            Some("ada".to_owned())
        );
    }

    #[test]
    fn refuses_founding_and_joining_together_and_an_operator_without_founding() {
        let join = format!("bi.join={FINGERPRINT}@10.10.0.1:7443");
        let check =
            |words: &str| MachineConfig::from_kernel_command_line(&format!("{NET_1} {words}"));

        let error = check(&format!("bi.found {OPERATOR} {join}")).unwrap_err();
        assert_eq!(error, ConfigError::FoundAndJoin);
        assert!(error.to_string().contains("`found` and `join`"), "{error}");

        let error = check("bi.found").unwrap_err();
        assert_eq!(error, ConfigError::FoundWithoutOperator);
        assert!(
            error
                .to_string()
                .contains("a mainframe founded without an operator key could never be managed"),
            "{error}"
        );

        let error = check(&format!("{join} {OPERATOR}")).unwrap_err();
        assert_eq!(error, ConfigError::OperatorWithoutFound);
        assert!(
            error
                .to_string()
                .contains("`operator` is given without `found`"),
            "{error}"
        );

        let error = check(&format!("bi.found {OPERATOR} {OPERATOR}")).unwrap_err();
        assert_eq!(
            error,
            ConfigError::Repeated {
                word: OPERATOR.to_owned()
            }
        );
    }

    #[test]
    fn refuses_a_malformed_join_address_or_operator() {
        for word in [
            "bi.join=10.10.0.1:7443".to_owned(),
            format!("bi.join={FINGERPRINT}@"),
            "bi.join=abc@10.10.0.1:7443".to_owned(),
            "bi.operator=ada".to_owned(),
            format!("bi.operator=ada lovelace:{FINGERPRINT}"),
            format!("bi.operator=:{FINGERPRINT}"),
            "bi.operator=ada:1234".to_owned(),
        ] {
            let error =
                MachineConfig::from_kernel_command_line(&format!("{NET_1} bi.found {word}"))
                    .unwrap_err();
            let named = word.split_whitespace().next().unwrap();
            assert!(
                matches!(&error, ConfigError::Malformed { word: found, .. } if found == named),
                "{word}: {error:?}"
            );
            assert!(error.to_string().contains(named), "{error}");
        }
    }

    #[test]
    fn reads_program_arguments() {
        let config = MachineConfig::from_program_arguments(["big-iron", "--name", "a"]).unwrap();
        assert_eq!(config.name, "a");
        assert_eq!(config.listen, SocketAddr::new(ipv4(127, 0, 0, 1), 7443));
        assert!(config.interfaces.is_empty());
        assert_eq!(config.reachable_address(), config.listen);

        let config =
            MachineConfig::from_program_arguments(["big-iron", "--advertise", "10.1.2.3:9000"])
                .unwrap();
        assert_eq!(
            config.reachable_address(),
            SocketAddr::new(ipv4(10, 1, 2, 3), 9000)
        );
        let operator = format!("ada:{FINGERPRINT}");
        let join = format!("{FINGERPRINT}@10.10.0.1:7443");
        let config =
            MachineConfig::from_program_arguments(["big-iron", "--found", "--operator", &operator])
                .unwrap();
        assert!(config.found && config.operator.is_some());
        let config = MachineConfig::from_program_arguments(["big-iron", "--join", &join]).unwrap();
        assert_eq!(config.join.map(|address| address.endpoints.len()), Some(1));

        let refused = |arguments: &[&str]| {
            MachineConfig::from_program_arguments(arguments)
                .unwrap_err()
                .to_string()
        };
        let text = refused(&[
            "big-iron",
            "--found",
            "--operator",
            &operator,
            "--join",
            &join,
        ]);
        assert!(text.contains("`found` and `join`"), "{text}");
        let text = refused(&["big-iron", "--found"]);
        assert!(text.contains("without an operator key"), "{text}");
        let text = refused(&["big-iron", "--join", &join, "--operator", &operator]);
        assert!(
            text.contains("`operator` is given without `found`"),
            "{text}"
        );
        let text = refused(&["big-iron", "--join", "nonsense"]);
        assert!(text.contains("join address"), "{text}");
        let text = refused(&["big-iron", "--found", "--operator", "ada:12"]);
        assert!(text.contains("fingerprint"), "{text}");
    }
}
