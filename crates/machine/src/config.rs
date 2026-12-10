//! A machine's settings, read from the kernel command line inside a virtual machine or from
//! program arguments outside one.

use std::ffi::OsString;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use clap::Parser;

/// The port every machine listens on.
pub const MACHINE_PORT: u16 = 7443;

const DEFAULT_NAME: &str = "machine";

/// One network interface to configure, found by its hardware address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterfaceConfig {
    pub hardware_address: [u8; 6],
    pub address: IpAddr,
    pub prefix_length: u8,
    pub gateway: Option<IpAddr>,
}

/// Everything a machine needs to know before it starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineConfig {
    pub name: String,
    pub listen: SocketAddr,
    pub advertise: Option<SocketAddr>,
    pub found: bool,
    pub join: Option<String>,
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
    Malformed { word: String, reason: &'static str },
    #[error("setting `{word}` uses an IPv6 address; only IPv4 is supported")]
    Ipv6Unsupported { word: String },
    #[error("the kernel command line has no `bi.net` setting")]
    MissingNetwork,
    #[error("`bi.found` and `bi.join` cannot both be given")]
    FoundAndJoin,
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
    /// Start a new mainframe.
    #[arg(long, conflicts_with = "join")]
    found: bool,
    /// Join an existing mainframe.
    #[arg(long)]
    join: Option<String>,
}

impl MachineConfig {
    /// Reads the `bi.` settings from a kernel command line, ignoring every other word.
    ///
    /// # Errors
    ///
    /// Returns an error naming the offending word for an unknown `bi.` setting, a repeated
    /// single-valued setting, a malformed value or an IPv6 address. Also returns an error when
    /// no `bi.net` is given or when both `bi.found` and `bi.join` are given.
    pub fn from_kernel_command_line(text: &str) -> Result<MachineConfig, ConfigError> {
        let mut name: Option<String> = None;
        let mut advertise: Option<SocketAddr> = None;
        let mut found = false;
        let mut join: Option<String> = None;
        let mut interfaces = Vec::new();

        for word in text
            .split_whitespace()
            .filter(|word| word.starts_with("bi."))
        {
            let (key, value) = match word.split_once('=') {
                Some((key, value)) => (key, Some(value)),
                None => (word, None),
            };
            let repeated = || ConfigError::Repeated {
                word: word.to_owned(),
            };
            let missing_value = || ConfigError::Malformed {
                word: word.to_owned(),
                reason: "a value is required",
            };
            match key {
                "bi.name" => {
                    let value = value
                        .filter(|value| !value.is_empty())
                        .ok_or_else(missing_value)?;
                    if name.replace(value.to_owned()).is_some() {
                        return Err(repeated());
                    }
                }

                "bi.net" => {
                    interfaces.push(parse_interface(word, value.ok_or_else(missing_value)?)?)
                }
                "bi.advertise" => {
                    let address = parse_ipv4(word, value.ok_or_else(missing_value)?)?;
                    if advertise
                        .replace(SocketAddr::new(address, MACHINE_PORT))
                        .is_some()
                    {
                        return Err(repeated());
                    }
                }

                "bi.found" => {
                    if value.is_some() {
                        return Err(ConfigError::Malformed {
                            word: word.to_owned(),
                            reason: "`bi.found` takes no value",
                        });
                    }

                    if found {
                        return Err(repeated());
                    }

                    found = true;
                }

                "bi.join" => {
                    let value = value
                        .filter(|value| !value.is_empty())
                        .ok_or_else(missing_value)?;
                    if join.replace(value.to_owned()).is_some() {
                        return Err(repeated());
                    }
                }

                _ => {
                    return Err(ConfigError::UnknownSetting {
                        word: word.to_owned(),
                    });
                }
            }
        }

        if interfaces.is_empty() {
            return Err(ConfigError::MissingNetwork);
        }

        if found && join.is_some() {
            return Err(ConfigError::FoundAndJoin);
        }

        Ok(MachineConfig {
            name: name.unwrap_or_else(|| DEFAULT_NAME.to_owned()),
            listen: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), MACHINE_PORT),
            advertise,
            found,
            join,
            interfaces,
        })
    }

    /// Reads settings from program arguments, for running outside a virtual machine. The first
    /// item is the program name. Interfaces are always empty.
    ///
    /// # Errors
    ///
    /// Returns clap's error for unknown, malformed or conflicting arguments, and for `--help`
    /// and `--version`; `clap::Error::exit` prints it and exits with the right status.
    pub fn from_program_arguments<I, T>(arguments: I) -> Result<MachineConfig, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString> + Clone,
    {
        let arguments = Arguments::try_parse_from(arguments)?;
        Ok(MachineConfig {
            name: arguments.name,
            listen: arguments.listen,
            advertise: arguments.advertise,
            found: arguments.found,
            join: arguments.join,
            interfaces: Vec::new(),
        })
    }

    /// The address other machines should use to reach this one: the advertised address, else
    /// the first configured interface's address on the machine port, else the listen address.
    #[must_use]
    pub fn reachable_address(&self) -> SocketAddr {
        if let Some(advertise) = self.advertise {
            return advertise;
        }

        match self.interfaces.first() {
            Some(interface) => SocketAddr::new(interface.address, MACHINE_PORT),
            None => self.listen,
        }
    }
}

/// Parses `<hardware address>,<address>/<prefix length>[,<gateway>]` from one `bi.net` word.
fn parse_interface(word: &str, value: &str) -> Result<InterfaceConfig, ConfigError> {
    let malformed = |reason| ConfigError::Malformed {
        word: word.to_owned(),
        reason,
    };
    let parts: Vec<&str> = value.split(',').collect();
    let (hardware_text, network_text, gateway_text) = match parts.as_slice() {
        [hardware, network] => (*hardware, *network, None),
        [hardware, network, gateway] => (*hardware, *network, Some(*gateway)),
        _ => {
            return Err(malformed(
                "expected <hardware address>,<address>/<prefix length>[,<gateway>]",
            ));
        }
    };

    let mut hardware_address = [0_u8; 6];
    let octets: Vec<&str> = hardware_text.split(':').collect();
    if octets.len() != hardware_address.len() {
        return Err(malformed(
            "a hardware address has six octets separated by `:`",
        ));
    }

    for (byte, octet) in hardware_address.iter_mut().zip(octets) {
        if octet.len() != 2 {
            return Err(malformed(
                "each hardware address octet is two hexadecimal digits",
            ));
        }

        *byte = u8::from_str_radix(octet, 16)
            .map_err(|_| malformed("each hardware address octet is two hexadecimal digits"))?;
    }

    let (address_text, prefix_text) = network_text
        .split_once('/')
        .ok_or_else(|| malformed("expected <address>/<prefix length>"))?;
    let address = parse_ipv4(word, address_text)?;
    let prefix_length = prefix_text
        .parse::<u8>()
        .ok()
        .filter(|prefix_length| *prefix_length <= 32)
        .ok_or_else(|| malformed("the prefix length is a number from 0 to 32"))?;
    let gateway = gateway_text
        .map(|text| parse_ipv4(word, text))
        .transpose()?;

    Ok(InterfaceConfig {
        hardware_address,
        address,
        prefix_length,
        gateway,
    })
}

/// Parses an IP address, rejecting IPv6 with its own error.
fn parse_ipv4(word: &str, text: &str) -> Result<IpAddr, ConfigError> {
    match text.parse::<IpAddr>() {
        Ok(address @ IpAddr::V4(_)) => Ok(address),
        Ok(IpAddr::V6(_)) => Err(ConfigError::Ipv6Unsupported {
            word: word.to_owned(),
        }),
        Err(_) => Err(ConfigError::Malformed {
            word: word.to_owned(),
            reason: "not an IP address",
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    use super::{ConfigError, InterfaceConfig, MachineConfig};

    const NET_1: &str = "bi.net=52:54:00:00:01:01,10.0.2.15/24,10.0.2.2";

    fn ipv4(a: u8, b: u8, c: u8, d: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(a, b, c, d))
    }

    #[test]
    fn reads_a_full_line_mixed_with_kernel_words() {
        let line = format!(
            "console=ttyAMA0 quiet bi.name=machine-1 {NET_1} root=/dev/ram0 bi.advertise=10.10.0.1 bi.found panic=-1\n"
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
                interfaces: vec![InterfaceConfig {
                    hardware_address: [0x52, 0x54, 0x00, 0x00, 0x01, 0x01],
                    address: ipv4(10, 0, 2, 15),
                    prefix_length: 24,
                    gateway: Some(ipv4(10, 0, 2, 2)),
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
        let line =
            format!("{NET_1} bi.net=52:54:00:00:02:0a,192.168.7.3/16 bi.join=some-opaque-text");
        let config = MachineConfig::from_kernel_command_line(&line).unwrap();
        assert_eq!(config.name, "machine");
        assert_eq!(config.join.as_deref(), Some("some-opaque-text"));
        assert_eq!(config.interfaces.len(), 2);
        assert_eq!(
            config.interfaces[1].hardware_address,
            [0x52, 0x54, 0x00, 0x00, 0x02, 0x0a]
        );
        assert_eq!(config.interfaces[1].address, ipv4(192, 168, 7, 3));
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
    fn accepts_found_alone() {
        let config = MachineConfig::from_kernel_command_line(&format!("{NET_1} bi.found")).unwrap();
        assert!(config.found);
        assert_eq!(config.join, None);
    }

    #[test]
    fn rejects_found_with_join() {
        let result =
            MachineConfig::from_kernel_command_line(&format!("{NET_1} bi.found bi.join=abc"));
        assert_eq!(result, Err(ConfigError::FoundAndJoin));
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
        assert!(
            MachineConfig::from_program_arguments(["big-iron", "--found", "--join", "x"]).is_err()
        );
    }
}
