use gpui::{Pixels, Point};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct TrafficLightRequest {
    sequence: u64,
    position: Point<Pixels>,
}

impl TrafficLightRequest {
    pub(super) fn newer(a: Option<Self>, b: Option<Self>) -> Option<Self> {
        match (a, b) {
            (Some(a), Some(b)) if b.sequence > a.sequence => Some(b),
            (Some(a), _) => Some(a),
            (None, b) => b,
        }
    }
}

#[derive(Default)]
pub(super) struct TrafficLightRequests {
    issued: u64,
    applied: u64,
    pending: Option<TrafficLightRequest>,
    stale_dropped: u64,
}

impl TrafficLightRequests {
    pub(super) fn request(&mut self, position: Point<Pixels>) -> TrafficLightRequest {
        self.issued += 1;
        let request = TrafficLightRequest {
            sequence: self.issued,
            position,
        };
        self.pending = Some(request);
        request
    }

    pub(super) fn pending(&self) -> Option<TrafficLightRequest> {
        self.pending
    }

    pub(super) fn for_frame(&mut self) -> Option<TrafficLightRequest> {
        self.pending
    }

    pub(super) fn accept(&mut self, request: TrafficLightRequest) -> Option<Point<Pixels>> {
        if request.sequence <= self.applied {
            self.stale_dropped += 1;
            return None;
        }
        self.applied = request.sequence;
        if self
            .pending
            .is_some_and(|pending| pending.sequence <= request.sequence)
        {
            self.pending = None;
        }
        Some(request.position)
    }

    pub(super) fn stale_dropped(&self) -> u64 {
        self.stale_dropped
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::window::{
        deferred_presents::{DeferredPresents, Pending, Supersedes},
        native_views::Layout,
    };
    use gpui::{point, px};

    struct Frame;

    impl Pending for Frame {
        fn is_ready(&self) -> bool {
            true
        }

        fn is_stale(&self) -> bool {
            false
        }
    }

    fn planned_with(requests: &mut TrafficLightRequests) -> Layout {
        let mut layout = Layout::default();
        layout.set_traffic_light(requests.for_frame());
        layout
    }

    #[test]
    fn a_frame_that_never_draws_keeps_the_traffic_light_move_for_the_next_frame() {
        let mut requests = TrafficLightRequests::default();
        let closed = point(px(14.), px(18.));
        requests.request(closed);
        let skipped = planned_with(&mut requests);
        assert!(skipped.traffic_light.is_some());
        drop(skipped);
        let next = planned_with(&mut requests);
        let carried = next
            .traffic_light
            .expect("the next frame carries the move the skipped frame dropped");
        assert_eq!(requests.accept(carried), Some(closed));
        assert_eq!(requests.pending(), None);
        assert_eq!(planned_with(&mut requests).traffic_light, None);
    }

    #[test]
    fn a_deferred_frame_never_restores_an_older_traffic_light_position() {
        let mut requests = TrafficLightRequests::default();
        let mut queue: DeferredPresents<Frame, Layout> = DeferredPresents::default();
        let older = point(px(14.), px(18.));
        let newer = point(px(80.), px(18.));
        requests.request(older);
        queue.push(Frame, planned_with(&mut requests));
        let immediate = requests.request(newer);
        assert_eq!(requests.accept(immediate), Some(newer));
        let (_, delivered) = queue.take_ready().expect("the stalled frame presents");
        let stale = delivered
            .traffic_light
            .expect("the deferred frame carries its own move");
        assert_eq!(requests.accept(stale), None);
        assert_eq!(requests.stale_dropped(), 1);
    }

    #[test]
    fn a_synchronous_frame_superseding_a_queued_one_keeps_the_newest_move() {
        let mut requests = TrafficLightRequests::default();
        let mut queue: DeferredPresents<Frame, Layout> = DeferredPresents::default();
        let older = point(px(14.), px(18.));
        let newer = point(px(80.), px(18.));
        requests.request(older);
        queue.push(Frame, planned_with(&mut requests));
        let immediate = requests.request(newer);
        assert_eq!(requests.accept(immediate), Some(newer));
        let merged = queue.supersede_all(planned_with(&mut requests));
        if let Some(request) = merged.traffic_light {
            assert_eq!(requests.accept(request), None);
        }

        let in_frame = requests.request(older);
        let mut newest = Layout::default();
        newest.set_traffic_light(Some(in_frame));
        let mut stale = Layout::default();
        stale.set_traffic_light(Some(immediate));
        assert_eq!(newest.over(stale).traffic_light, Some(in_frame));
        let mut stale = Layout::default();
        stale.set_traffic_light(Some(immediate));
        let mut newest = Layout::default();
        newest.set_traffic_light(Some(in_frame));
        assert_eq!(stale.over(newest).traffic_light, Some(in_frame));
    }
}
