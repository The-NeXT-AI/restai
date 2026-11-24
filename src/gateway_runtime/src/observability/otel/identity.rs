//! Generate raw propagation IDs on the caller; allocate SDK Contexts only for recording spans.
//! Scoped IDs use the SDK's supported IdGenerator extension, not private SDK state.
use opentelemetry::{
    Context,
    trace::{
        SpanBuilder, SpanContext, SpanId, SpanKind, TraceContextExt, TraceFlags, TraceId,
        TraceState, Tracer,
    },
};
use opentelemetry_sdk::trace::{
    IdGenerator, RandomIdGenerator, Sampler, SamplingDecision, SdkTracer, ShouldSample,
};
use std::cell::Cell;
thread_local! { static IDS: Cell<(Option<TraceId>, Option<SpanId>)> = const { Cell::new((None, None)) }; }
#[derive(Debug)]
pub(super) struct AssignedIds;
impl IdGenerator for AssignedIds {
    fn new_trace_id(&self) -> TraceId {
        IDS.with(|slot| {
            let (trace, span) = slot.get();
            slot.set((None, span));
            trace.unwrap_or_else(|| RandomIdGenerator::default().new_trace_id())
        })
    }
    fn new_span_id(&self) -> SpanId {
        IDS.with(|slot| {
            let (trace, span) = slot.get();
            slot.set((trace, None));
            span.unwrap_or_else(|| RandomIdGenerator::default().new_span_id())
        })
    }
}
struct Restore((Option<TraceId>, Option<SpanId>));
impl Drop for Restore {
    fn drop(&mut self) {
        IDS.with(|slot| slot.set(self.0));
    }
}
pub(super) fn carrier(parent: &SpanContext, ratio: f64, kind: SpanKind) -> SpanContext {
    let trace = if parent.is_valid() {
        parent.trace_id()
    } else {
        RandomIdGenerator::default().new_trace_id()
    };
    let sampled = if parent.is_valid() {
        parent.is_sampled()
    } else {
        Sampler::TraceIdRatioBased(ratio)
            .should_sample(None, trace, "", &kind, &[], &[])
            .decision
            == SamplingDecision::RecordAndSample
    };
    SpanContext::new(
        trace,
        RandomIdGenerator::default().new_span_id(),
        if sampled {
            TraceFlags::SAMPLED
        } else {
            TraceFlags::default()
        },
        false,
        TraceState::default(),
    )
}
pub(super) fn build(
    tracer: &SdkTracer,
    builder: SpanBuilder,
    parent: &Context,
    id: &SpanContext,
) -> Context {
    let trace = (!parent.span().span_context().is_valid()).then_some(id.trace_id());
    let _restore = Restore(IDS.with(|slot| slot.replace((trace, Some(id.span_id())))));
    Context::new().with_span(tracer.build_with_context(builder, parent))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn assigned_ids_preserve_sampling_and_do_not_escape_the_build_scope() {
        for ratio in [0.0, 1.0] {
            let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder()
                .with_id_generator(AssignedIds)
                .with_sampler(Sampler::ParentBased(Box::new(Sampler::TraceIdRatioBased(
                    ratio,
                ))))
                .build();
            use opentelemetry::trace::{Span as _, TracerProvider};
            let tracer = provider.tracer("identity-test");
            let parent = Context::new();
            let id = carrier(parent.span().span_context(), ratio, SpanKind::Server);
            let root = build(&tracer, tracer.span_builder("server"), &parent, &id);
            assert_eq!(&id, root.span().span_context());
            assert_eq!(root.span().is_recording(), ratio == 1.0);
            let child_id = carrier(&id, ratio, SpanKind::Client);
            let child = build(&tracer, tracer.span_builder("client"), &root, &child_id);
            assert_eq!(&child_id, child.span().span_context());
            assert_eq!(
                child.span().span_context().trace_id(),
                root.span().span_context().trace_id()
            );
            assert_ne!(
                tracer.start("ordinary").span_context().span_id(),
                child.span().span_context().span_id()
            );
        }
    }

    #[test]
    fn raw_propagation_identity_is_allocation_free_and_preserves_unsampled_parent() {
        let empty = SpanContext::empty_context();
        for _ in 0..32 {
            std::hint::black_box(carrier(&empty, 0., SpanKind::Server));
        }
        let allocations = allocation_counter::measure(|| {
            for _ in 0..1000 {
                let root = carrier(&empty, 0., SpanKind::Server);
                let child = carrier(&root, 1., SpanKind::Client);
                assert!(root.is_valid() && child.is_valid());
                assert!(!root.is_sampled() && !child.is_sampled());
                assert_eq!(root.trace_id(), child.trace_id());
                assert_ne!(root.span_id(), child.span_id());
            }
        });
        assert_eq!(allocations.count_total, 0);
    }
}
