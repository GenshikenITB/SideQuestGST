use google_sheets4::{client, hyper, hyper_rustls, Sheets, chrono};
use google_sheets4::api::{ValueRange, BatchUpdateSpreadsheetRequest, Request, DeleteDimensionRequest, DimensionRange};
use serde::Deserialize;
use serde_json::{json, Value};
use common::normalize_name;
use crate::models::{EventMessage, QuestPayload, RegistrationPayload, NewCommunityPayload, ProofPayload, EditPayload, DeletePayload};

pub type HubType = Sheets<hyper_rustls::HttpsConnector<hyper::client::HttpConnector>>;

/// Why an event could not be handled.
#[derive(Debug, PartialEq)]
pub enum EventError {
    /// Can work later (network, quota, token, missing tab): try the same event again.
    Temporary(String),
    /// Can never work, however often it is tried.
    Permanent(String),
}

/// `BadRequest` is every error answer with a JSON body, 429 and 503 too: the status is inside it.
impl From<client::Error> for EventError {
    fn from(e: client::Error) -> Self {
        let status_400 = match &e {
            client::Error::BadRequest(body) => body["error"]["code"] == 400,
            client::Error::Failure(response) => response.status() == 400,
            _ => false,
        };
        let text = e.to_string().trim_end().to_string();
        if status_400 { EventError::Permanent(text) } else { EventError::Temporary(text) }
    }
}

fn parse_payload<'a, T: Deserialize<'a>>(event: &'a EventMessage) -> Result<T, EventError> {
    serde_json::from_str(&event.payload)
        .map_err(|e| EventError::Permanent(format!("bad {} payload: {e}", event.event_type)))
}

/// Safe to repeat: rows that are already there are not appended again.
/// `published_at` is written into the new rows.
pub async fn process_event(hub: &HubType, spreadsheet_id: &str, event: &EventMessage, published_at: chrono::DateTime<chrono::Utc>) -> Result<(), EventError> {
    println!("Processing Event: {}", event.event_type);
    let published_at = published_at.to_rfc3339();

    match event.event_type.as_str() {
        "CREATE_QUEST" => {
            let data: QuestPayload = parse_payload(event)?;
            if find_row_index(hub, spreadsheet_id, "Quests!A:A", &[&data.quest_id]).await?.is_some() {
                println!("Quest {} is already in the sheet", data.quest_id);
                return Ok(());
            }
            let values = vec![vec![
                json!(data.quest_id),
                json!(data.title),
                json!(data.category),
                json!(data.slots),
                json!(data.organizer_name),
                json!(data.schedule),
                json!(data.platform),
                json!(data.description),
                json!(data.deadline),
                json!(published_at),
            ]];
            append_to_sheet(hub, spreadsheet_id, "Quests!A1", values).await
        },

        "EDIT_QUEST" => {
            let data: EditPayload = parse_payload(event)?;
            let Some(row_number) = find_row_index(hub, spreadsheet_id, "Quests!A:A", &[&data.quest_id]).await? else {
                eprintln!("EDIT_QUEST: Quest id {} not found", data.quest_id);
                return Ok(());
            };

            // read full row so we can do a safe read-modify-write (avoid writing nulls)
            let read_range = format!("Quests!A{}:J{}", row_number, row_number);
            let rows = read_rows(hub, spreadsheet_id, &read_range).await?;
            // prepare existing row with 10 columns (A..J)
            let mut existing: Vec<String> = vec!["".to_string(); 10];
            if let Some(first_row) = rows.get(0) {
                for (i, cell) in first_row.iter().enumerate().take(10) {
                    existing[i] = cell.as_str().unwrap_or("").to_string();
                }
            }

            // column mapping (0-based):
            // 0: quest_id, 1: title, 2: category, 3: slots, 4: organizer_name,
            // 5: schedule, 6: platform, 7: description, 8: deadline, 9: created_at
            existing[1] = data.title;
            existing[3] = data.slots.to_string();
            existing[5] = data.schedule;
            existing[6] = data.platform;
            existing[7] = data.description;
            existing[8] = data.deadline;

            // write back the full updated row (A..J)
            let values_json = vec![existing.into_iter().map(Value::String).collect::<Vec<_>>()];
            let req = ValueRange { values: Some(values_json), ..Default::default() };
            hub.spreadsheets().values_update(req, spreadsheet_id, &read_range)
                .value_input_option("RAW")
                .doit().await?;
            println!("✅ Applied edit to quest {} at row {}", data.quest_id, row_number);
            Ok(())
        },

        "DELETE_QUEST" => {
            let data: DeletePayload = parse_payload(event)?;
            delete_quest_cascade(hub, spreadsheet_id, &data.quest_id).await
        },
        
        "TAKE_QUEST" => {
            let data: RegistrationPayload = parse_payload(event)?;
            // Leave the status alone: a repeated /take must not undo a later COMPLETED.
            if find_row_index(hub, spreadsheet_id, "Participants!A:B", &[&data.quest_id, &data.user_id]).await?.is_some() {
                println!("User {} has already taken quest {}", data.user_id, data.quest_id);
                return Ok(());
            }
            let values = vec![vec![
                json!(data.quest_id),
                json!(data.user_id),
                json!(data.user_tag),
                json!("ON_PROGRESS"),
                json!(published_at),
            ]];
            append_to_sheet(hub, spreadsheet_id, "Participants!A1", values).await
        },

        "RETAKE_QUEST" => {
            let data: RegistrationPayload = parse_payload(event)?;
            update_participant_status(hub, spreadsheet_id, &data.quest_id, &data.user_id, "ON_PROGRESS").await
        },

        "REGISTER_COMMUNITY" => {
            let data: NewCommunityPayload = parse_payload(event)?;
            let rows = read_rows(hub, spreadsheet_id, "Communities!A:A").await?;
            let target = normalize_name(&data.community_name);
            let duplicate = rows.iter()
                .filter_map(|row| row.get(0).and_then(|v| v.as_str()))
                .any(|cell| normalize_name(cell) == target);
            if duplicate {
                println!("Skipping duplicate community registration for '{}'", data.community_name);
                return Ok(());
            }
            let values = vec![vec![
                json!(data.community_name),
                json!(data.leader_id),
                json!(published_at),
            ]];
            append_to_sheet(hub, spreadsheet_id, "Communities!A1", values).await
        },

        "SUBMIT_PROOF" => {
            let data: ProofPayload = parse_payload(event)?;
            // Also when the proof is there already: if old entries are replayed, the status can be an earlier one again.
            update_participant_status(hub, spreadsheet_id, &data.quest_id, &data.user_id, "COMPLETED").await?;
            if find_row_index(hub, spreadsheet_id, "Submissions!A:C", &[&data.quest_id, &data.user_id, &data.proof_url]).await?.is_some() {
                println!("Proof of user {} for quest {} is already in the sheet", data.user_id, data.quest_id);
                return Ok(());
            }
            let values = vec![vec![
                json!(data.quest_id),
                json!(data.user_id),
                json!(data.proof_url),
                json!(published_at),
            ]];
            append_to_sheet(hub, spreadsheet_id, "Submissions!A1", values).await
        },

        "DROP_QUEST" => {
            let data: RegistrationPayload = parse_payload(event)?;
            update_participant_status(hub, spreadsheet_id, &data.quest_id, &data.user_id, "DROPPED").await
        }

        _ => {
            println!("Unknown event type: {}", event.event_type);
            Ok(())
        }
    }
}

/// Every failure is temporary here, 400 too: the ranges do not come from the event, and
/// Google answers 400 when a tab is missing or renamed.
async fn read_rows(hub: &HubType, spreadsheet_id: &str, range: &str) -> Result<Vec<Vec<Value>>, EventError> {
    match hub.spreadsheets().values_get(spreadsheet_id, range).doit().await {
        Ok((_, found)) => Ok(found.values.unwrap_or_default()),
        Err(e) => Err(EventError::Temporary(format!("reading {range}: {}", e.to_string().trim_end()))),
    }
}

/// RAW, so that text typed by a member is never run as a formula and long Discord IDs stay text.
async fn append_to_sheet(hub: &HubType, spreadsheet_id: &str, range: &str, values: Vec<Vec<Value>>) -> Result<(), EventError> {
    let req = ValueRange { values: Some(values), ..Default::default() };
    hub.spreadsheets().values_append(req, spreadsheet_id, range)
        .value_input_option("RAW")
        .doit().await?;
    println!("Success write to {}", range);
    Ok(())
}

async fn update_participant_status(hub: &HubType, spreadsheet_id: &str, quest_id: &str, user_id: &str, new_status: &str) -> Result<(), EventError> {
    let rows = read_rows(hub, spreadsheet_id, "Participants!A:D").await?;
    let Some(index) = find_row(&rows, &[quest_id, user_id]) else {
        eprintln!("No participant row for user {} in quest {}, status {} not set", user_id, quest_id, new_status);
        return Ok(());
    };
    // Only a dropped quest can be taken again: a repeated /take must not undo a later COMPLETED.
    // VERIFIED is set by hand in the sheet, a proof must not undo it.
    let old_status = rows[index].get(3).and_then(|v| v.as_str()).unwrap_or("");
    if old_status == new_status
        || (new_status == "ON_PROGRESS" && old_status != "DROPPED")
        || (new_status == "COMPLETED" && old_status.eq_ignore_ascii_case("VERIFIED"))
    {
        println!("User {} Quest {} stays {}", user_id, quest_id, old_status);
        return Ok(());
    }
    let update_range = format!("Participants!D{}", index + 1);
    let req = ValueRange { 
        values: Some(vec![vec![json!(new_status)]]), 
        ..Default::default() 
    };
    hub.spreadsheets().values_update(req, spreadsheet_id, &update_range)
        .value_input_option("RAW")
        .doit().await?;
    println!("✅ Updated User {} Quest {} to {}", user_id, quest_id, new_status);
    Ok(())
}

pub async fn check_deadlines_job(hub: &HubType, spreadsheet_id: &str) {
    println!("Running Deadline Check...");
    let quests_res = hub.spreadsheets().values_get(spreadsheet_id, "Quests!A:I").doit().await;

    let parts_res = hub.spreadsheets().values_get(spreadsheet_id, "Participants!A:D").doit().await;

    if let (Ok((_, q_range)), Ok((_, p_range))) = (quests_res, parts_res) {
        let q_rows = q_range.values.unwrap_or_default();
        let p_rows = p_range.values.unwrap_or_default();
        let now = chrono::Utc::now();

        use std::collections::HashMap;
        let mut quest_deadlines: HashMap<String, chrono::DateTime<chrono::FixedOffset>> = HashMap::new();

        for row in q_rows {
            if row.len() >= 9 {
                let q_id = row[0].as_str().unwrap_or("").to_string();
                let deadline_str = row[8].as_str().unwrap_or("");
                
                if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(deadline_str) {
                    quest_deadlines.insert(q_id, dt);
                }
            }
        }
        for (index, row) in p_rows.iter().enumerate() {
            if row.len() >= 4 {
                let q_id = row[0].as_str().unwrap_or("");
                let status = row[3].as_str().unwrap_or("");

                if status == "ON_PROGRESS" {
                    if let Some(deadline) = quest_deadlines.get(q_id) {
                        if now > *deadline {
                            println!("Quest {} expired for row {}. Marking FAILED.", q_id, index+1);

                            let row_number = index + 1;
                            let update_range = format!("Participants!D{}", row_number);
                             let req = ValueRange { 
                                values: Some(vec![vec![json!("FAILED")]]), 
                                ..Default::default() 
                            };
                            
                            let _ = hub.spreadsheets().values_update(req, spreadsheet_id, &update_range)
                                .value_input_option("RAW")
                                .doit().await;
                        }
                    }
                }
            }
        }
    }
    println!("Deadline Check Finished.");
}

/// Index of the first row that starts with the given cells.
fn find_row(rows: &[Vec<Value>], keys: &[&str]) -> Option<usize> {
    rows.iter().position(|row| {
        keys.iter().enumerate().all(|(i, key)| row.get(i).and_then(|v| v.as_str()).unwrap_or("") == *key)
    })
}

/// The same in a range of the sheet, as a row number (from 1).
async fn find_row_index(hub: &HubType, spreadsheet_id: &str, range: &str, keys: &[&str]) -> Result<Option<usize>, EventError> {
    let rows = read_rows(hub, spreadsheet_id, range).await?;
    Ok(find_row(&rows, keys).map(|i| i + 1))
}

async fn delete_quest_cascade(hub: &HubType, spreadsheet_id: &str, quest_id: &str) -> Result<(), EventError> {
    let (_, meta) = hub.spreadsheets().get(spreadsheet_id).doit().await
        .map_err(|e| EventError::Temporary(format!("reading the list of tabs: {}", e.to_string().trim_end())))?;
    let sheets = meta.sheets.unwrap_or_default();

    let mut quests_sheet_id: Option<i32> = None;
    let mut participants_sheet_id: Option<i32> = None;
    for s in sheets {
        if let Some(props) = s.properties {
            match props.title.as_deref() {
                Some("Quests") => quests_sheet_id = props.sheet_id,
                Some("Participants") => participants_sheet_id = props.sheet_id,
                _ => {}
            }
        }
    }

    let q_sid = quests_sheet_id.ok_or_else(|| EventError::Temporary("Quests sheet not found".to_string()))?;
    let p_sid = participants_sheet_id.ok_or_else(|| EventError::Temporary("Participants sheet not found".to_string()))?;

    let Some(quest_row_number) = find_row_index(hub, spreadsheet_id, "Quests!A:A", &[quest_id]).await? else {
        eprintln!("DELETE_QUEST: Quest id {} not found", quest_id);
        return Ok(());
    };

    let p_rows = read_rows(hub, spreadsheet_id, "Participants!A:A").await?;
    let mut participant_row_indices: Vec<usize> = Vec::new();
    for (i, row) in p_rows.iter().enumerate().skip(1) {
        if row.len() >= 1 && row[0].as_str().unwrap_or("") == quest_id {
            participant_row_indices.push(i);
        }
    }

    let mut requests: Vec<Request> = Vec::new();

    participant_row_indices.sort_unstable_by(|a, b| b.cmp(a));
    for idx in participant_row_indices {
        let dr = DimensionRange {
            sheet_id: Some(p_sid),
            dimension: Some("ROWS".to_string()),
            start_index: Some(idx as i32),
            end_index: Some((idx + 1) as i32),
        };
        requests.push(Request { delete_dimension: Some(DeleteDimensionRequest { range: Some(dr) }), ..Default::default() });
    }

    let q_idx = quest_row_number - 1;
    let q_dr = DimensionRange {
        sheet_id: Some(q_sid),
        dimension: Some("ROWS".to_string()),
        start_index: Some(q_idx as i32),
        end_index: Some((q_idx + 1) as i32),
    };
    requests.push(Request { delete_dimension: Some(DeleteDimensionRequest { range: Some(q_dr) }), ..Default::default() });

    let batch = BatchUpdateSpreadsheetRequest { requests: Some(requests), ..Default::default() };
    hub.spreadsheets().batch_update(batch, spreadsheet_id).doit().await?;
    println!("✅ Cascade deleted quest {}", quest_id);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, VecDeque};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    /// Google Sheets on 127.0.0.1, as far as these tests need it.
    #[derive(Default)]
    struct FakeSheets {
        tabs: HashMap<String, Vec<Vec<Value>>>,
        /// Errors to answer with: at the next request with this method, with this status,
        /// after (true) or instead of (false) doing the work.
        errors: VecDeque<(&'static str, u16, bool)>,
        writes: Vec<String>,
    }

    impl FakeSheets {
        fn rows(&self, tab: &str) -> Vec<Vec<Value>> {
            self.tabs.get(tab).cloned().unwrap_or_default()
        }

        fn answer(&mut self, method: &str, path: &str, body: Value) -> (u16, String) {
            let error = self.errors.front().copied().filter(|e| e.0 == method);
            if error.is_some() {
                self.errors.pop_front();
            }
            let mut answer = json!({});
            if !matches!(error, Some((_, _, false))) {
                let range = path.split("/values/").nth(1).unwrap().split('?').next().unwrap();
                let (tab, cells) = range.split_once('!').unwrap();
                if method != "GET" {
                    self.writes.push(path.to_string());
                }
                let rows = self.tabs.entry(tab.to_string()).or_default();
                match method {
                    // Like Google: no "values" at all when the range is empty.
                    "GET" if rows.is_empty() => {}
                    "GET" => answer = json!({ "values": rows }),
                    "POST" => rows.push(body["values"][0].as_array().unwrap().clone()),
                    _ => {
                        let row: usize = cells.strip_prefix('D').unwrap().parse().unwrap();
                        rows[row - 1][3] = body["values"][0][0].clone();
                    }
                }
            }
            match error {
                Some((_, status, _)) => (status, json!({ "error": { "code": status, "message": "fake" } }).to_string()),
                None => (200, answer.to_string()),
            }
        }
    }

    fn start(fake: FakeSheets) -> (HubType, Arc<Mutex<FakeSheets>>) {
        let fake = Arc::new(Mutex::new(fake));
        let state = fake.clone();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut reader = BufReader::new(stream.unwrap());
                let mut head = String::new();
                while !head.ends_with("\r\n\r\n") && reader.read_line(&mut head).unwrap() > 0 {}
                let length = head.lines().find_map(|l| l.strip_prefix("content-length: ")).map_or(0, |n| n.parse().unwrap());
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let mut request = head.split(' ');
                let (method, path) = (request.next().unwrap(), request.next().unwrap());
                let (status, answer) = state.lock().unwrap().answer(method, path, serde_json::from_slice(&body).unwrap_or_default());
                write!(reader.get_mut(), "HTTP/1.1 {status} X\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{answer}", answer.len()).unwrap();
            }
        });

        let connector = hyper_rustls::HttpsConnectorBuilder::new().with_native_roots().unwrap().https_or_http().enable_http1().build();
        let mut hub = Sheets::new(hyper::Client::builder().build(connector), "token".to_string());
        hub.base_url(url);
        (hub, fake)
    }

    async fn send(hub: &HubType, event_type: &str, payload: Value) -> Result<(), EventError> {
        let event = EventMessage { event_type: event_type.to_string(), payload: payload.to_string() };
        process_event(hub, "sheet", &event, chrono::DateTime::from_timestamp_millis(1764547200000).unwrap()).await
    }

    fn take() -> Value {
        json!({ "quest_id": "q1", "user_id": "123456789012345678", "user_tag": "=1+1" })
    }

    #[tokio::test]
    async fn test_temporary_failures_write_one_row() {
        // The last one is an append that worked although the answer says otherwise.
        let errors = [("GET", 503, false), ("GET", 400, false), ("POST", 429, false), ("POST", 503, true)];
        let (hub, fake) = start(FakeSheets { errors: errors.into(), ..Default::default() });

        for _ in errors {
            assert!(matches!(send(&hub, "TAKE_QUEST", take()).await, Err(EventError::Temporary(_))));
        }
        assert_eq!(send(&hub, "TAKE_QUEST", take()).await, Ok(()));

        let fake = fake.lock().unwrap();
        assert_eq!(fake.rows("Participants"), [[
            json!("q1"), json!("123456789012345678"), json!("=1+1"), json!("ON_PROGRESS"), json!("2025-12-01T00:00:00+00:00"),
        ]]);
        assert!(fake.writes[0].contains("valueInputOption=RAW"));
    }

    #[tokio::test]
    async fn test_repeated_events_write_one_row() {
        let (hub, fake) = start(FakeSheets::default());
        let quest = json!({
            "quest_id": "q1", "title": "t", "category": "c", "slots": 5, "deadline": "d", "organizer_name": "o",
            "description": "x", "schedule": "s", "platform": "p",
        });
        let proof = json!({ "quest_id": "q1", "user_id": "123456789012345678", "proof_url": "https://example.com/1.png" });
        let community = json!({ "community_name": "GenBalok", "leader_id": "1" });

        for _ in 0..2 {
            assert_eq!(send(&hub, "REGISTER_COMMUNITY", community.clone()).await, Ok(()));
            assert_eq!(send(&hub, "CREATE_QUEST", quest.clone()).await, Ok(()));
            assert_eq!(send(&hub, "TAKE_QUEST", take()).await, Ok(()));
            assert_eq!(send(&hub, "SUBMIT_PROOF", proof.clone()).await, Ok(()));
        }

        for tab in ["Communities", "Quests", "Participants", "Submissions"] {
            assert_eq!(fake.lock().unwrap().rows(tab).len(), 1, "{tab}");
        }
        assert_eq!(fake.lock().unwrap().writes.len(), 5);

        for (event_type, status) in [
            ("RETAKE_QUEST", "COMPLETED"), ("DROP_QUEST", "DROPPED"), ("TAKE_QUEST", "DROPPED"), ("RETAKE_QUEST", "ON_PROGRESS"),
        ] {
            assert_eq!(send(&hub, event_type, take()).await, Ok(()));
            assert_eq!(fake.lock().unwrap().rows("Participants")[0][3], status);
        }

        // The stream is replayed: the proof is there already, the status is not COMPLETED any more.
        assert_eq!(send(&hub, "SUBMIT_PROOF", proof.clone()).await, Ok(()));
        assert_eq!(fake.lock().unwrap().rows("Participants")[0][3], "COMPLETED");
        // Set by staff in the sheet.
        fake.lock().unwrap().tabs.get_mut("Participants").unwrap()[0][3] = json!("Verified");
        assert_eq!(send(&hub, "SUBMIT_PROOF", proof).await, Ok(()));
        assert_eq!(fake.lock().unwrap().rows("Participants")[0][3], "Verified");
        assert_eq!(fake.lock().unwrap().rows("Submissions").len(), 1);
    }

    #[tokio::test]
    async fn test_what_cannot_work() {
        let (hub, fake) = start(FakeSheets { errors: [("POST", 400, false)].into(), ..Default::default() });
        assert!(matches!(send(&hub, "TAKE_QUEST", take()).await, Err(EventError::Permanent(_))));
        assert!(matches!(send(&hub, "TAKE_QUEST", json!({ "quest_id": "q1" })).await, Err(EventError::Permanent(_))));
        assert!(fake.lock().unwrap().writes.is_empty());
    }

    #[tokio::test]
    async fn test_missing_row_and_unknown_event_are_done() {
        let (hub, fake) = start(FakeSheets::default());
        for event_type in ["DROP_QUEST", "RETAKE_QUEST", "WEB_SUBMISSION"] {
            assert_eq!(send(&hub, event_type, take()).await, Ok(()));
        }
        assert!(fake.lock().unwrap().writes.is_empty());

        // A proof is kept even when nobody took the quest.
        let proof = json!({ "quest_id": "q1", "user_id": "1", "proof_url": "u" });
        assert_eq!(send(&hub, "SUBMIT_PROOF", proof).await, Ok(()));
        assert_eq!(fake.lock().unwrap().rows("Submissions").len(), 1);
    }
}
