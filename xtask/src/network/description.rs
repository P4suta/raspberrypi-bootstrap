use super::{Fault, Health, INTERFACE, Symptoms, Unavailable};
use anyhow::{Result, ensure};
use serde::Deserialize;

const IPV4: i32 = 2;
const MAIN_TABLE: u32 = 254;
const UNICAST: u32 = 1;

/// The fields of a networkd link description that recovery reads.
/// networkd names them in `src/network/networkd-json.c`.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Description {
    name: String,
    administrative_state: AdministrativeState,
    carrier_state: CarrierState,
    #[serde(default)]
    addresses: Vec<Address>,
    #[serde(default)]
    routes: Vec<Route>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum AdministrativeState {
    Pending,
    Initialized,
    Configuring,
    Configured,
    Unmanaged,
    Failed,
    Linger,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum CarrierState {
    Off,
    NoCarrier,
    Dormant,
    DegradedCarrier,
    Carrier,
    Enslaved,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Address {
    family: i32,
    config_source: String,
    #[serde(default)]
    config_state: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Route {
    family: i32,
    destination_prefix_length: u8,
    table: u32,
    #[serde(rename = "Type")]
    kind: u32,
    #[serde(default)]
    config_state: Option<String>,
}

/// networkd joins configuration flags with commas, such as `configured,removing`.
fn configured(state: Option<&str>) -> bool {
    state.is_some_and(|state| {
        let flags: Vec<_> = state.split(',').collect();
        flags.contains(&"configured") && !flags.contains(&"removing")
    })
}

/// Classifies the outcome of `networkctl status --json=short eth0`.
/// Only a readable description can report missing carrier, so any other outcome is a fault.
pub(super) fn health(status: Result<Vec<u8>, Unavailable>) -> Health {
    status
        .and_then(|json| describe(&json).map_err(|_| Unavailable::Unreadable))
        .unwrap_or_else(|cause| Health::Faulty(Fault::StatusUnavailable(cause)))
}

fn describe(json: &[u8]) -> Result<Health> {
    let link: Description = serde_json::from_slice(json)?;
    ensure!(
        link.name == INTERFACE,
        "networkd described another link instead of {INTERFACE}"
    );
    let managed = match link.administrative_state {
        AdministrativeState::Pending
        | AdministrativeState::Initialized
        | AdministrativeState::Configuring
        | AdministrativeState::Configured => true,
        AdministrativeState::Unmanaged
        | AdministrativeState::Failed
        | AdministrativeState::Linger => false,
    };
    let carrier = match link.carrier_state {
        CarrierState::Off | CarrierState::NoCarrier | CarrierState::Dormant => false,
        CarrierState::DegradedCarrier | CarrierState::Carrier | CarrierState::Enslaved => true,
    };
    if managed && !carrier {
        return Ok(Health::NoCarrier);
    }
    let lease = link.addresses.iter().any(|address| {
        address.family == IPV4
            && address.config_source == "DHCPv4"
            && configured(address.config_state.as_deref())
    });
    let route = link.routes.iter().any(|route| {
        route.family == IPV4
            && route.destination_prefix_length == 0
            && route.table == MAIN_TABLE
            && route.kind == UNICAST
            && configured(route.config_state.as_deref())
    });
    let failed = matches!(link.administrative_state, AdministrativeState::Failed);
    Ok(
        Symptoms::new(failed, !lease, !route).map_or(Health::Healthy, |symptoms| {
            Health::Faulty(Fault::Observed(symptoms))
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::health;
    use crate::network::{Fault, Health, Symptoms, Unavailable};
    use anyhow::{Context, Result};
    use serde_json::{Value, json};

    fn link(state: &str, carrier: &str, addresses: &[Value], routes: &[Value]) -> Vec<u8> {
        json!({
            "Index": 2,
            "Name": "eth0",
            "AdministrativeState": state,
            "OperationalState": "routable",
            "CarrierState": carrier,
            "AddressState": "routable",
            "IPv4AddressState": "routable",
            "Addresses": addresses,
            "Routes": routes,
        })
        .to_string()
        .into_bytes()
    }

    fn lease() -> Value {
        json!({"Family":2,"Address":[192,0,2,10],"PrefixLength":24,"ConfigSource":"DHCPv4","ConfigProvider":[192,0,2,1],"ConfigState":"configured"})
    }

    fn management() -> Value {
        json!({"Family":2,"Address":[172,30,254,249],"PrefixLength":30,"ConfigSource":"static","ConfigState":"configured"})
    }

    fn default_route() -> Value {
        json!({"Family":2,"Destination":[0,0,0,0],"DestinationPrefixLength":0,"Gateway":[192,0,2,1],"Table":254,"Type":1,"ConfigSource":"DHCPv4","ConfigState":"configured"})
    }

    fn faulty(failed: bool, missing_lease: bool, missing_route: bool) -> Result<Health> {
        Ok(Health::Faulty(Fault::Observed(
            Symptoms::new(failed, missing_lease, missing_route).context("fixture symptoms")?,
        )))
    }

    #[test]
    fn a_configured_link_with_a_lease_and_default_route_is_healthy() {
        let description = link(
            "configured",
            "carrier",
            &[management(), lease()],
            &[default_route()],
        );
        assert_eq!(health(Ok(description)), Health::Healthy);
    }

    #[test]
    fn a_static_management_address_does_not_stand_in_for_the_lease() -> Result<()> {
        let removing = json!({"Family":2,"Address":[192,0,2,10],"PrefixLength":24,"ConfigSource":"DHCPv4","ConfigState":"configured,removing"});
        let foreign = json!({"Family":2,"Address":[192,0,2,10],"PrefixLength":24,"ConfigSource":"foreign","ConfigState":"configured"});
        let ipv6 = json!({"Family":10,"Address":[32,1,13,184,0,0,0,0,0,0,0,0,0,0,0,10],"PrefixLength":64,"ConfigSource":"DHCPv4","ConfigState":"configured"});
        for addresses in [
            vec![management()],
            vec![management(), removing],
            vec![foreign],
            vec![ipv6],
        ] {
            assert_eq!(
                health(Ok(link(
                    "configured",
                    "carrier",
                    &addresses,
                    &[default_route()]
                ))),
                faulty(false, true, false)?,
                "{addresses:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn only_an_ipv4_default_route_in_the_main_table_counts() -> Result<()> {
        let ipv6 = json!({"Family":10,"Destination":[0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0],"DestinationPrefixLength":0,"Table":254,"Type":1,"ConfigSource":"NDisc","ConfigState":"configured"});
        let subnet = json!({"Family":2,"Destination":[192,0,2,0],"DestinationPrefixLength":24,"Table":254,"Type":1,"ConfigSource":"foreign","ConfigState":"configured"});
        let other_table = json!({"Family":2,"Destination":[0,0,0,0],"DestinationPrefixLength":0,"Table":100,"Type":1,"ConfigSource":"static","ConfigState":"configured"});
        let unreachable = json!({"Family":2,"Destination":[0,0,0,0],"DestinationPrefixLength":0,"Table":254,"Type":7,"ConfigSource":"static","ConfigState":"configured"});
        let removing = json!({"Family":2,"Destination":[0,0,0,0],"DestinationPrefixLength":0,"Table":254,"Type":1,"ConfigSource":"DHCPv4","ConfigState":"removing"});
        for routes in [
            vec![],
            vec![ipv6, subnet],
            vec![other_table],
            vec![unreachable],
            vec![removing],
        ] {
            assert_eq!(
                health(Ok(link("configured", "carrier", &[lease()], &routes))),
                faulty(false, false, true)?,
                "{routes:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn a_failed_link_is_a_fault_even_while_its_lease_remains() -> Result<()> {
        assert_eq!(
            health(Ok(link(
                "failed",
                "carrier",
                &[lease()],
                &[default_route()]
            ))),
            faulty(true, false, false)?
        );
        assert_eq!(
            health(Ok(link("failed", "no-carrier", &[], &[]))),
            faulty(true, true, true)?
        );
        Ok(())
    }

    #[test]
    fn missing_carrier_on_a_managed_link_is_not_a_fault() -> Result<()> {
        for state in ["pending", "initialized", "configuring", "configured"] {
            for carrier in ["off", "no-carrier", "dormant"] {
                assert_eq!(
                    health(Ok(link(state, carrier, &[management()], &[]))),
                    Health::NoCarrier,
                    "{state} {carrier}"
                );
            }
        }
        assert_eq!(
            health(Ok(link("unmanaged", "no-carrier", &[], &[]))),
            faulty(false, true, true)?
        );
        Ok(())
    }

    #[test]
    fn absent_address_and_route_lists_mean_neither_is_present() -> Result<()> {
        let description =
            json!({"Name":"eth0","AdministrativeState":"configuring","CarrierState":"carrier"});
        assert_eq!(
            health(Ok(description.to_string().into_bytes())),
            faulty(false, true, true)?
        );
        Ok(())
    }

    #[test]
    fn a_failed_status_query_is_a_fault_rather_than_missing_carrier() {
        for cause in [Unavailable::Failed, Unavailable::TimedOut] {
            assert_eq!(
                health(Err(cause)),
                Health::Faulty(Fault::StatusUnavailable(cause))
            );
        }
    }

    #[test]
    fn another_link_or_an_unknown_networkd_state_is_an_unreadable_status() -> Result<()> {
        let mut other: Value = serde_json::from_slice(&link(
            "configured",
            "carrier",
            &[lease()],
            &[default_route()],
        ))?;
        other["Name"] = json!("eth1");
        for description in [
            other.to_string().into_bytes(),
            link("reconfiguring", "carrier", &[lease()], &[default_route()]),
            link("configured", "partial", &[lease()], &[default_route()]),
            b"".to_vec(),
            b"[]".to_vec(),
        ] {
            let text = String::from_utf8_lossy(&description).into_owned();
            assert_eq!(
                health(Ok(description)),
                Health::Faulty(Fault::StatusUnavailable(Unavailable::Unreadable)),
                "{text}"
            );
        }
        Ok(())
    }
}
