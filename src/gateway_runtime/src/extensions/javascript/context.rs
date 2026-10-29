//! Fresh projected context snapshots, without a serde_json DOM round trip.
use crate::{billing::BillingRecord, plugin::RequestContext, state::Phase};
use serde::{Serialize, Serializer, ser::SerializeMap};
use serde_json::Value;
use smallvec::SmallVec;
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
};

#[derive(Clone, Copy)]
enum Field {
    Billing,
    ClientModel,
    Metadata,
    Phase,
    RequestId,
    Route,
}
impl Field {
    fn name(self) -> &'static str {
        match self {
            Self::Billing => "billing",
            Self::ClientModel => "client_model",
            Self::Metadata => "metadata",
            Self::Phase => "phase",
            Self::RequestId => "request_id",
            Self::Route => "route",
        }
    }
    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "billing" => Self::Billing,
            "client_model" => Self::ClientModel,
            "metadata" => Self::Metadata,
            "phase" => Self::Phase,
            "request_id" => Self::RequestId,
            "route" => Self::Route,
            _ => return None,
        })
    }
}
#[derive(Clone)]
pub(super) struct Projection(Arc<[Field]>);
impl Projection {
    pub(super) fn new(fields: Option<&[String]>) -> Self {
        // Preserve both Map implementations' observable key order, including
        // preserve_order feature unification and duplicate projected names.
        let mut order = serde_json::Map::new();
        if let Some(fields) = fields {
            for field in fields {
                if let Some(field) = Field::parse(field) {
                    order.insert(field.name().into(), Value::Null);
                }
            }
        } else {
            for name in [
                "request_id",
                "route",
                "client_model",
                "phase",
                "billing",
                "metadata",
            ] {
                order.insert(name.into(), Value::Null);
            }
        }
        Self(
            order
                .keys()
                .map(|s| Field::parse(s).unwrap())
                .collect::<Vec<_>>()
                .into(),
        )
    }
    pub(super) fn view<'a>(&'a self, ctx: &'a RequestContext) -> View<'a> {
        View {
            ctx,
            projection: self,
        }
    }
    pub(super) fn snapshot(&self, ctx: &RequestContext) -> Snapshot {
        let has = |name| self.0.iter().any(|f| f.name() == name);
        Snapshot {
            projection: self.clone(),
            request_id: ctx.id,
            phase: ctx.state.phase(),
            route: has("route").then(|| ctx.route.clone()),
            client_model: has("client_model").then(|| ctx.client_model.clone()),
            billing: has("billing").then(|| ctx.billing.clone()),
            metadata: has("metadata").then(|| ctx.metadata.clone()),
        }
    }
}
pub(super) struct View<'a> {
    ctx: &'a RequestContext,
    projection: &'a Projection,
}
pub(super) struct Snapshot {
    projection: Projection,
    request_id: u64,
    phase: Phase,
    route: Option<String>,
    client_model: Option<String>,
    billing: Option<BillingRecord>,
    metadata: Option<HashMap<String, Value>>,
}
fn phase(p: Phase) -> &'static str {
    match p {
        Phase::Accepted => "Accepted",
        Phase::Reading => "Reading",
        Phase::Routing => "Routing",
        Phase::Connecting => "Connecting",
        Phase::Headers => "Headers",
        Phase::Streaming => "Streaming",
        Phase::Completed => "Completed",
        Phase::Failed => "Failed",
        Phase::Cancelled => "Cancelled",
    }
}
struct Billing<'a>(&'a BillingRecord);
impl Serialize for Billing<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        static ORDER: LazyLock<Vec<String>> = LazyLock::new(|| {
            serde_json::to_value(BillingRecord::default())
                .unwrap()
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect()
        });
        let b = self.0;
        let mut m = s.serialize_map(Some(ORDER.len()))?;
        for name in ORDER.iter() {
            match name.as_str() {
                "input_tokens" => m.serialize_entry(name, &b.input_tokens)?,
                "output_tokens" => m.serialize_entry(name, &b.output_tokens)?,
                "cached_input_tokens" => m.serialize_entry(name, &b.cached_input_tokens)?,
                "cache_creation_input_tokens" => {
                    m.serialize_entry(name, &b.cache_creation_input_tokens)?
                }
                "cache_write_ttls" => m.serialize_entry(name, &b.cache_write_ttls)?,
                "units" => m.serialize_entry(name, &b.units)?,
                "tier" => m.serialize_entry(name, &b.tier)?,
                "amount" => m.serialize_entry(name, &b.amount)?,
                "currency" => m.serialize_entry(name, &b.currency)?,
                "metadata" => m.serialize_entry(name, &b.metadata)?,
                _ => unreachable!(),
            }
        }
        m.end()
    }
}
struct Metadata<'a>(&'a HashMap<String, Value>);
impl Serialize for Metadata<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        static SORTED: LazyLock<bool> = LazyLock::new(|| {
            let mut m = serde_json::Map::new();
            m.insert("b".into(), Value::Null);
            m.insert("a".into(), Value::Null);
            m.keys().next().unwrap() == "a"
        });
        let mut m = s.serialize_map(Some(self.0.len()))?;
        let mut entries: SmallVec<[_; 16]> = self.0.iter().collect();
        if *SORTED {
            entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
        }
        for (key, value) in entries {
            m.serialize_entry(key, value)?;
        }
        m.end()
    }
}
impl Serialize for View<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let c = self.ctx;
        let mut m = s.serialize_map(Some(self.projection.0.len()))?;
        for f in self.projection.0.iter().copied() {
            match f {
                Field::Billing => m.serialize_entry(f.name(), &Billing(&c.billing))?,
                Field::ClientModel => m.serialize_entry(f.name(), &c.client_model)?,
                Field::Metadata => m.serialize_entry(f.name(), &Metadata(&c.metadata))?,
                Field::Phase => m.serialize_entry(f.name(), phase(c.state.phase()))?,
                Field::RequestId => m.serialize_entry(f.name(), &c.id.to_string())?,
                Field::Route => m.serialize_entry(f.name(), &c.route)?,
            }
        }
        m.end()
    }
}
impl Serialize for Snapshot {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut m = s.serialize_map(Some(self.projection.0.len()))?;
        for f in self.projection.0.iter().copied() {
            match f {
                Field::Billing => {
                    m.serialize_entry(f.name(), &Billing(self.billing.as_ref().unwrap()))?
                }
                Field::ClientModel => {
                    m.serialize_entry(f.name(), self.client_model.as_ref().unwrap())?
                }
                Field::Metadata => {
                    m.serialize_entry(f.name(), &Metadata(self.metadata.as_ref().unwrap()))?
                }
                Field::Phase => m.serialize_entry(f.name(), phase(self.phase))?,
                Field::RequestId => m.serialize_entry(f.name(), &self.request_id.to_string())?,
                Field::Route => m.serialize_entry(f.name(), self.route.as_ref().unwrap())?,
            }
        }
        m.end()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn original(c: &RequestContext, fields: Option<&[String]>) -> Value {
        let all = json!({"request_id":c.id.to_string(),"route":c.route,"client_model":c.client_model,"phase":format!("{:?}",c.state.phase()),"billing":c.billing,"metadata":c.metadata});
        if let Some(fields) = fields {
            let mut m = serde_json::Map::new();
            for f in fields {
                if let Some(v) = all.get(f) {
                    m.insert(f.clone(), v.clone());
                }
            }
            Value::Object(m)
        } else {
            all
        }
    }
    #[test]
    fn views_and_snapshots_preserve_values_and_key_order() {
        let mut c = RequestContext::new(u64::MAX, "/context".into());
        c.client_model = "m".into();
        c.billing.input_tokens = Some(5);
        c.metadata.insert("z".into(), json!({"b":2,"a":1}));
        c.metadata.insert("a".into(), json!("x"));
        for fields in [
            None,
            Some(vec![]),
            Some(vec![
                "route".into(),
                "billing".into(),
                "route".into(),
                "metadata".into(),
                "request_id".into(),
            ]),
        ] {
            let p = Projection::new(fields.as_deref());
            let expected = serde_json::to_string(&original(&c, fields.as_deref())).unwrap();
            assert_eq!(serde_json::to_string(&p.view(&c)).unwrap(), expected);
            assert_eq!(serde_json::to_string(&p.snapshot(&c)).unwrap(), expected);
        }
    }
    #[test]
    fn owned_snapshots_are_fresh_and_do_not_alias_mutable_context() {
        let mut c = RequestContext::new(1, "/before".into());
        c.metadata.insert("v".into(), json!(1));
        let p = Projection::new(None);
        let old = p.snapshot(&c);
        c.route = "/after".into();
        c.metadata.insert("v".into(), json!(2));
        c.billing.input_tokens = Some(9);
        c.state.advance(Phase::Reading).unwrap();
        assert_eq!(serde_json::to_value(old).unwrap()["metadata"]["v"], 1);
        assert_eq!(
            serde_json::to_value(p.view(&c)).unwrap(),
            original(&c, None)
        );
    }
}
