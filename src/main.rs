use serde::{Serialize, Deserialize}; 
use crate::nostr::serde_json;
use std::path::Path;
use std::collections::HashMap;
use regex::Regex;
use nostr_gossip_memory::prelude::*;
use nostr_sdk::prelude::*;

const ROOT_PATH: &str = "data/nostr";

#[derive(Debug, Deserialize)]
struct HugoConfig {
    nostr: Option<Config>
}

#[derive(Debug, Deserialize)]
#[allow(non_snake_case)]
struct Config {
    author: Option<PublicKey>,
    relays: Option<Vec<String>>,
    discoveryRelays: Option<Vec<String>>,
    filter: Option<Filter>
}

#[derive(Serialize, Deserialize)]
#[allow(non_snake_case)]
struct State {
    lastSync: Timestamp,
    coordinatesIdsMap: HashMap<String, String>
}

#[derive(Serialize, Deserialize, Clone)]
struct PublicKeyData {
    npub: String,
    nprofile: String
}

#[derive(Serialize, Deserialize)]
#[allow(non_snake_case)]
struct EventData {
    note: String,
    nevent: String,
    pubkeyData: PublicKeyData,

    #[serde(skip_serializing_if = "Option::is_none")]
    linksMap: Option<HashMap<String, String>>
}

#[tokio::main]
async fn main() -> Result<()> {

    // Read in mandatory configs
    let hugo_toml = std::fs::read_to_string("hugo.toml").expect("no hugo.toml file found");
    let hugo_conf: HugoConfig = toml::from_str(&hugo_toml).expect("could not parse hugo.toml file");
    let config: Config = hugo_conf.nostr.expect("no nostr config found in hugo.toml file");
    
    // Set up paths etc.
    let root_path = Path::new(ROOT_PATH);
    let events_dir_path = root_path.join("events");
    let state_path = root_path.join("state.json");
    std::fs::create_dir_all(root_path)?;
    let link_re = Regex::new(r"nostr:((npub|note|nprofile|nevent|naddr)1[02-9ac-hj-np-z]+)").unwrap();
    
    // Get previous state or set up a new one
    let mut state = match std::fs::read_to_string(&state_path) {
        Ok(s) => serde_json::from_str(&s)?,
        Err(_) => State { lastSync: Timestamp::zero(), coordinatesIdsMap: HashMap::new() }
    };
    let mut ids_coordinates_map: HashMap<String, String> = state.coordinatesIdsMap.iter().map(|(c, i)| (i.clone(), c.clone())).collect();

    // Set up filter
    let mut filter = match config.filter {
        Some(f) => {
            if f.until == None {
                f.until(Timestamp::now())
            } else {
                f
            }
        },
        None => match config.author {
            Some(author) => {
                let kinds = [
                    Kind::Metadata,
                    Kind::TextNote,
                    Kind::EventDeletion,
                    Kind::LongFormTextNote
                ];
                Filter::new().authors([author]).kinds(kinds).until(Timestamp::now())
            },
            None => panic!("Add at least nostr.author key as npub/nprofile in hugo.conf or add nostr.filter")
        }
    };
    if state.lastSync != Timestamp::zero() {
        filter = filter.since(state.lastSync + 1);
    }
    let next_last_sync = filter.until.unwrap();

    // Set up client relays
    let client;
    if let Some(relays) = config.relays {
        client = Client::default();
        for r in relays {
            if let Err(err) = client.add_relay(&r).capabilities(RelayCapabilities::READ).await {
                panic!("Could not add read relay {r}: {err}");
            }
        }
    } else {
        let gossip = NostrGossipMemory::unbounded();
        client = Client::builder().gossip(gossip).build();
        if let Some(discovery_relays) = config.discoveryRelays {
            for r in discovery_relays {
                if let Err(err) = client.add_relay(&r).capabilities(RelayCapabilities::DISCOVERY).await {
                    panic!("Could not add discovery relay {r}: {err}");
                }
            }
        } else {
            let damus_relay = "wss://relay.damus.io";
            if let Err(err) = client.add_relay(damus_relay).capabilities(RelayCapabilities::DISCOVERY).await {
                panic!("Could not add discovery relay {damus_relay}: {err}");
            }
            let purple_relay = "wss://purplepag.es";
            if let Err(err) = client.add_relay(purple_relay).capabilities(RelayCapabilities::DISCOVERY).await {
                panic!("Could not add discovery relay {purple_relay}: {err}");
            }
        } 
    }
    client.connect().await;
    
    // Process and categorize events
    let mut stream = client.stream_events(filter).await?;
    let mut pubkeys: HashMap<String, PublicKeyData> = HashMap::new();
    let mut deletions: Vec<Event> = vec![];
    while let Some((_, Ok(event))) = stream.next().await {
        match event.verify() {
            Err(_) => continue,
            _ => ()
        }
        if event.kind == Kind::EventDeletion {
            deletions.push(event);
            continue;
        }
        let event_id = event.id.to_hex();
        let event_dir_path = events_dir_path.join(&event_id);
        let event_path = event_dir_path.join("event.json");
        let meta_path = event_dir_path.join("meta.json");
        tokio::fs::create_dir_all(&event_dir_path).await?;
        tokio::fs::write(event_path, event.as_json().as_bytes()).await?;

        // Compose meta.json
        let pubkey = event.pubkey.to_hex();
        let pubkey_data = match pubkeys.get(&pubkey) {
            Some(pkd) => pkd.clone(),
            None => {
                let pkd = PublicKeyData {
                    npub: event.pubkey.to_bech32()?,
                    nprofile: Nip19Profile::new(event.pubkey.clone(), vec![]).to_bech32()?
                };
                let pkd_clone = pkd.clone();
                pubkeys.insert(pubkey, pkd);
                pkd_clone
            }
        };
        let mut links_map: HashMap<String, String> = HashMap::new();
        for (_, [b, _]) in link_re.captures_iter(&event.content).map(|c| c.extract()) {
            if let Ok(n) = Nip19::from_bech32(b) {
                let n_str = match n {
                    Nip19::Pubkey(e) => e.to_hex(),
                    Nip19::EventId(e) => e.to_hex(),
                    Nip19::Profile(e) => e.public_key.to_hex(),
                    Nip19::Event(e) => e.event_id.to_hex(),
                    Nip19::Coordinate(e) => format!("{}", e.coordinate),
                    _ => String::from("")
                };
                if n_str != "" {
                    links_map.insert(String::from(b), n_str);
                }
            }
        }
        let mut event_data = EventData {
            note: event.id.to_bech32()?,
            nevent: Nip19Event::new(event.id.clone()).to_bech32()?,
            pubkeyData: pubkey_data,
            linksMap: None
        };
        if !links_map.is_empty() {
            event_data.linksMap = Some(links_map);
        }
        let event_data_str = serde_json::to_string(&event_data)?;
        tokio::fs::write(meta_path, event_data_str.into_bytes()).await?;

        // Add to coordinate id map, possibly
        if let Some(c) = event.coordinate() {
            let c_kpi = format!("{c}");
            if let Some(old_id) = state.coordinatesIdsMap.insert(c_kpi.clone(), event_id.clone()) {
                ids_coordinates_map.insert(c_kpi, event_id);
                let old_event_dir_path = events_dir_path.join(&old_id);
                match std::fs::remove_dir_all(&old_event_dir_path) {
                    Ok(_) => println!("deleted {}", old_event_dir_path.display()),
                    _ => ()
                }
            }
        }

        println!("created {}", event_dir_path.display());
    }

    // Carry out event deletions 
    for del_event in deletions {
        if let Ok(_) = tokio::fs::try_exists(&events_dir_path).await {
            for tag in del_event.tags.filter(TagKind::e()) {
                if let Some(id) = tag.content() {
                    let event_dir_path = events_dir_path.join(&id);
                    let event_path = event_dir_path.join("event.json");
                    if let Ok(event_str) = std::fs::read_to_string(&event_path) {
                        let event: Event = serde_json::from_str(&event_str)?;
                        if event.pubkey == del_event.pubkey {
                            if let Err(err) = std::fs::remove_dir_all(&event_dir_path) {
                                println!("Warning, could not delete event {}, error: {}", event_dir_path.display(), err)
                            }
                            if let Some(c) = ids_coordinates_map.get(id) {
                                state.coordinatesIdsMap.remove(c);
                            }
                            println!("deleted {}", event_dir_path.display());
                        }
                    }
                }
            }
            for tag in del_event.tags.filter(TagKind::a()) {
                if let Some(c_kpi) = tag.content() {
                    if let Some(id) = state.coordinatesIdsMap.get(c_kpi) {
                        let event_dir_path = events_dir_path.join(id);
                        let event_path = event_dir_path.join("event.json");
                        if let Ok(event_str) = std::fs::read_to_string(&event_path) {
                            let event: Event = serde_json::from_str(&event_str)?;
                            if event.pubkey == del_event.pubkey && event.created_at <= del_event.created_at {
                                if let Err(err) = std::fs::remove_dir_all(&event_dir_path) {
                                    println!("Warning, could not delete addressable event {}, error: {}", event_dir_path.display(), err)
                                }
                                state.coordinatesIdsMap.remove(c_kpi);
                                println!("deleted {}", event_dir_path.display());
                            }
                        }
                    }
                }
            }
        }
    }

    // Save new state and other data
    state.lastSync = next_last_sync;
    let state_str = serde_json::to_string(&state)?;
    std::fs::write(&state_path, state_str.into_bytes()).expect(&format!("Could not write {}", state_path.display()));
    
    Ok(())
}
