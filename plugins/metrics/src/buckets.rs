use crate::sampler::Sample;
use serde_json::{json, Value};

// Input is sorted newest first. Only aggregate buckets on the requested page.
pub fn page(samples: &[Sample], width: i64, offset: usize, limit: usize) -> Value {
    let key = |s: &Sample| s.timestamp_ms.div_euclid(width);
    let mut buckets = Vec::new();
    let mut total = 0;
    for group in samples.chunk_by(|a, b| key(a) == key(b)) {
        if total >= offset && buckets.len() < limit {
            let start = key(&group[0]).saturating_mul(width);
            let mut metrics = json!({});
            macro_rules! summarize {
                ($($field:ident),*) => { $(
                    let mut count=0usize;
                    let (mut min,mut max,mut sum)=(f64::INFINITY,f64::NEG_INFINITY,0.0);
                    for value in group.iter().filter_map(|s|s.$field.map(|v|v as f64)){
                        count+=1;
                        min=min.min(value);
                        max=max.max(value);
                        sum+=value;
                    }
                    if count>0 {
                        metrics[stringify!($field)]=json!({"min":min,"avg":sum/count as f64,"max":max,"count":count});
                    }
                )* };
            }
            summarize!(
                cpu_load_1,
                mem_total_kb,
                mem_available_kb,
                mem_used_percent,
                disk_total_bytes,
                disk_available_bytes,
                disk_used_percent,
                battery_percent
            );
            buckets.push(json!({"timestamp_ms":start,"count":group.len(),"metrics":metrics}));
        }
        total += 1;
    }
    json!({"buckets":buckets,"total":total})
}

#[test]
fn buckets_page_after_grouping_and_ignore_missing_values() {
    let samples: Vec<_> = [
        (20, None),
        (19, Some(2.)),
        (18, None),
        (10, Some(4.)),
        (9, None),
    ]
    .into_iter()
    .map(|(timestamp_ms, cpu_load_1)| Sample {
        id: String::new(),
        timestamp_ms,
        cpu_load_1,
        ..Default::default()
    })
    .collect();
    let result = page(&samples, 10, 1, 1);
    assert_eq!(result["total"], 3);
    assert_eq!(
        result["buckets"],
        json!([{"timestamp_ms":10,"count":3,"metrics":{"cpu_load_1":{"min":2.0,"avg":3.0,"max":4.0,"count":2}}}])
    );
    assert_eq!(page(&samples, 10, 0, 1)["buckets"][0]["metrics"], json!({}));
    assert!(crate::request::parse_request("metrics_query", br#"{"bucket_ms":0}"#).is_err());
}
