use crate::{
    AnyElement, AnyEntity, AnyWeakEntity, App, AvailableSpace, Bounds, ContentMask, Context,
    Element, ElementId, Entity, EntityId, GlobalElementId, InspectorElementId, IntoElement,
    LayoutId, PaintIndex, Pixels, PrepaintStateIndex, Render, RenderOnce, Size, Style,
    StyleRefinement, TextStyle, WeakEntity,
};
use crate::{Empty, Window};
use anyhow::Result;
use collections::FxHashSet;
use refineable::Refineable;
use std::mem;
use std::{
    any::{TypeId, type_name},
    fmt,
    ops::Range,
    rc::Rc,
};

/// A dynamically-typed view handle that can be downcast to a specific `Entity<V>`.
///
/// This is the type-erased counterpart to [`ViewElement`]: it holds an entity plus
/// a function pointer to its render, and is itself a [`View`], so embedding it as an
/// element goes through the same [`ViewElement`] machinery as any other view.
#[derive(Clone, Debug)]
pub struct AnyView {
    entity: AnyEntity,
    render: fn(&AnyView, &mut Window, &mut App) -> AnyElement,
    view_type_name: &'static str,
}

impl<V: Render> From<Entity<V>> for AnyView {
    fn from(value: Entity<V>) -> Self {
        AnyView {
            entity: value.into_any(),
            render: any_view::render::<V>,
            view_type_name: type_name::<V>(),
        }
    }
}

impl AnyView {
    /// Embed this view as a cached [`ViewElement`] laid out at `style`.
    ///
    /// The rendered subtree is recycled from the previous frame unless
    /// [Context::notify] was called on the backing entity since it was rendered
    /// (or [Window::refresh] is called, which ignores caching).
    pub fn cached(self, style: StyleRefinement) -> ViewElement<AnyView> {
        self.into_element().cached(style)
    }

    /// Convert this to a weak handle.
    pub fn downgrade(&self) -> AnyWeakView {
        AnyWeakView {
            entity: self.entity.downgrade(),
            render: self.render,
            view_type_name: self.view_type_name,
        }
    }

    /// Convert this to a [Entity] of a specific type.
    /// If this handle does not contain a view of the specified type, returns itself in an `Err` variant.
    pub fn downcast<T: 'static>(self) -> Result<Entity<T>, Self> {
        match self.entity.downcast() {
            Ok(entity) => Ok(entity),
            Err(entity) => Err(Self {
                entity,
                render: self.render,
                view_type_name: self.view_type_name,
            }),
        }
    }

    /// Gets the [TypeId] of the underlying view.
    pub fn entity_type(&self) -> TypeId {
        self.entity.entity_type
    }

    /// The [`EntityId`] of this view.
    pub fn entity_id(&self) -> EntityId {
        self.entity.entity_id()
    }
}

impl PartialEq for AnyView {
    fn eq(&self, other: &Self) -> bool {
        self.entity == other.entity
    }
}

impl Eq for AnyView {}

/// `AnyView` is the type-erased [`View`]: its `render` is a function pointer rather
/// than a concrete type, but it participates in the reactive graph exactly like any
/// other view via [`ViewElement`].
impl View for AnyView {
    fn entity_id(&self) -> Option<EntityId> {
        Some(self.entity.entity_id())
    }

    #[cfg(not(gpui_hot_reload))]
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        (self.render)(&self, window, cx)
    }

    // The stored function pointer was captured from the original binary, so it must be looked up
    // in the jump table to reach the patched render.
    #[cfg(gpui_hot_reload)]
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        subsecond::HotFn::current(self.render).call((&self, window, cx))
    }
}

impl<V: 'static + Render> IntoElement for Entity<V> {
    type Element = ViewElement<Entity<V>>;

    fn into_element(self) -> Self::Element {
        ViewElement::with_type_name(self, type_name::<V>())
    }

    #[inline(never)]
    fn into_any_element(self) -> AnyElement {
        self.into_element().into_any()
    }
}

impl IntoElement for AnyView {
    type Element = ViewElement<AnyView>;

    fn into_element(self) -> Self::Element {
        let view_type_name = self.view_type_name;
        ViewElement::with_type_name(self, view_type_name)
    }
}

/// A weak, dynamically-typed view handle.
pub struct AnyWeakView {
    entity: AnyWeakEntity,
    render: fn(&AnyView, &mut Window, &mut App) -> AnyElement,
    view_type_name: &'static str,
}

impl AnyWeakView {
    /// Upgrade to a strong `AnyView` handle, if the view is still alive.
    pub fn upgrade(&self) -> Option<AnyView> {
        let entity = self.entity.upgrade()?;
        Some(AnyView {
            entity,
            render: self.render,
            view_type_name: self.view_type_name,
        })
    }
}

impl<V: 'static + Render> From<WeakEntity<V>> for AnyWeakView {
    fn from(view: WeakEntity<V>) -> Self {
        AnyWeakView {
            entity: view.into(),
            render: any_view::render::<V>,
            view_type_name: type_name::<V>(),
        }
    }
}

impl PartialEq for AnyWeakView {
    fn eq(&self, other: &Self) -> bool {
        self.entity == other.entity
    }
}

impl std::fmt::Debug for AnyWeakView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnyWeakView")
            .field("entity_id", &self.entity.entity_id)
            .finish_non_exhaustive()
    }
}

mod any_view {
    use crate::{AnyElement, AnyView, App, IntoElement, Render, Window};

    pub(crate) fn render<V: 'static + Render>(
        view: &AnyView,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let view = view.clone().downcast::<V>().unwrap();
        // Record the view's Render type name so the accessibility debug dump can
        // attribute nodes to the view that produced them.
        #[cfg(debug_assertions)]
        window
            .a11y
            .view_type_names
            .insert(view.entity_id(), std::any::type_name::<V>());
        view.update(cx, |view, cx| view.render(window, cx).into_any_element())
    }
}

/// A renderable that participates in GPUI's reactive graph — the unifying model
/// behind [`Render`] and [`RenderOnce`].
///
/// When `entity_id()` returns `Some`, that id becomes the view's identity: it gets
/// a unique element-id space (so internal `use_state` / `.id(..)` never collide
/// across siblings) and `cx.notify()` on that entity re-renders only this view's
/// subtree. `None` behaves like a stateless component.
///
/// You rarely implement `View` directly. `Entity<T: Render>` and any `T: RenderOnce`
/// get a blanket impl below; implement it by hand only when a component needs both
/// parent-supplied props *and* a backing entity for identity.
pub trait View: 'static + Sized {
    /// This view's identity, if it has one. A view typically holds the backing
    /// entity as a field and returns its [`EntityId`] here.
    ///
    /// The id becomes this view's [`ElementId`], so two views keyed on the same
    /// entity must not be rendered at the same position in the element tree
    /// (e.g. as siblings under the same parent): their internal element state
    /// (`use_state`, scroll offsets, etc.) would silently collide. Nesting is
    /// fine — the id is scoped by the parent path.
    fn entity_id(&self) -> Option<EntityId>;

    /// Render this view into an element tree, consuming `self`.
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement;
}

/// A stateless component (`RenderOnce`) is a `View` with no identity.
impl<T: RenderOnce> View for T {
    fn entity_id(&self) -> Option<EntityId> {
        None
    }

    #[inline]
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        RenderOnce::render(self, window, cx)
    }
}

/// An entity that renders itself (`Render`) is a `View` keyed on its own id.
impl<T: Render> View for Entity<T> {
    fn entity_id(&self) -> Option<EntityId> {
        Some(Entity::entity_id(self))
    }

    #[inline]
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        self.update(cx, |this, cx| {
            Render::render(this, window, cx).into_any_element()
        })
    }
}

impl<T: Render> Entity<T> {
    /// Embed this entity as a cached [`ViewElement`] laid out at `style`.
    ///
    /// The rendered subtree is reused until the entity is notified (or the
    /// cached bounds / text style change). Caching requires a definite size:
    /// a cached view is laid out from `style` and is *not* measured from its
    /// contents. Use [`ViewElement::new`] (or `.child(entity)`) for the
    /// uncached case.
    #[track_caller]
    pub fn cached(self, style: StyleRefinement) -> ViewElement<Entity<T>> {
        ViewElement::with_type_name(self, type_name::<T>()).cached(style)
    }
}

/// The element type for [`View`] implementations. Wraps a `View` and hooks it
/// into layout, prepaint, and paint. Constructed via [`ViewElement::new`].
#[doc(hidden)]
pub struct ViewElement<V: View> {
    view: Option<V>,
    entity_id: Option<EntityId>,
    cached_style: Option<StyleRefinement>,
    #[cfg(feature = "profiler")]
    view_type_name: &'static str,
    #[cfg(debug_assertions)]
    source: &'static core::panic::Location<'static>,
}

impl<V: View> ViewElement<V> {
    /// Wrap a [`View`] as an element.
    #[track_caller]
    pub fn new(view: V) -> Self {
        Self::with_type_name(view, type_name::<V>())
    }

    /// Wraps a view whose draw time profiling attributes to `view_type_name`,
    /// such as an entity's type rather than [`Entity`]'s.
    #[track_caller]
    #[cfg_attr(not(feature = "profiler"), expect(unused_variables))]
    pub(crate) fn with_type_name(view: V, view_type_name: &'static str) -> Self {
        let entity_id = view.entity_id();
        ViewElement {
            entity_id,
            cached_style: None,
            #[cfg(feature = "profiler")]
            view_type_name,
            view: Some(view),
            #[cfg(debug_assertions)]
            source: core::panic::Location::caller(),
        }
    }

    /// Enable caching of this view's rendered subtree, laid out at `style`.
    /// The composer supplies the layout style because caching skips rendering
    /// the contents to measure them.
    ///
    /// Crate-private on purpose: caching is only sound for entity-backed views,
    /// where [`Context::notify`] is the contract that busts the cache. A stateless
    /// view has no such contract, so a frozen subtree could never be invalidated.
    /// Reach this through [`Entity::cached`] or [`AnyView::cached`], which are
    /// entity-backed by construction.
    pub(crate) fn cached(mut self, style: StyleRefinement) -> Self {
        self.cached_style = Some(style);
        self
    }
}

pub(crate) const NEVER_DRAWN: u64 = 0;

struct ViewElementState {
    prepaint_range: Range<PrepaintStateIndex>,
    paint_range: Range<PaintIndex>,
    cache_key: ViewElementCacheKey,
    /// The entities the view accessed while it was last drawn, in any phase,
    /// restored when its prepaint is reused so the window stays subscribed.
    accessed_entities: FxHashSet<EntityId>,
    rem_dependent: bool,
    painted_effects: PaintEffects,
    painted_rem_size: Pixels,
    stale: bool,
    nested_views: Rc<[GlobalElementId]>,
    prepainted_in: u64,
    painted_in: u64,
}

struct ViewElementCacheKey {
    bounds: Bounds<Pixels>,
    content_mask: ContentMask<Pixels>,
    text_style: TextStyle,
    rem_size: Pixels,
    opacity: f32,
    paint_effects: PaintEffects,
    atlas_evictions: u64,
}

type PaintEffects = (
    Option<crate::PaintTransform>,
    smallvec::SmallVec<[crate::FadeRamp; 2]>,
);

#[cfg(not(gpui_hot_reload))]
#[inline]
fn render_view<V: View>(view: V, window: &mut Window, cx: &mut App) -> AnyElement {
    view.render(window, cx).into_any_element()
}

/// Every view and component render passes through this hot-patchable boundary, so the
/// patched code for that render and everything it calls runs on the next frame.
#[cfg(gpui_hot_reload)]
fn render_view<V: View>(view: V, window: &mut Window, cx: &mut App) -> AnyElement {
    #[inline(never)]
    fn render_view_impl<V: View>(view: V, window: &mut Window, cx: &mut App) -> AnyElement {
        view.render(window, cx).into_any_element()
    }

    subsecond::HotFn::current(render_view_impl::<V>).call((view, window, cx))
}

impl<V: View> Element for ViewElement<V> {
    type RequestLayoutState = Option<AnyElement>;
    type PrepaintState = Option<AnyElement>;

    fn id(&self) -> Option<ElementId> {
        self.entity_id.map(ElementId::View)
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        #[cfg(debug_assertions)]
        return Some(self.source);

        #[cfg(not(debug_assertions))]
        return None;
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        if let Some(entity_id) = self.entity_id {
            // Stateful path: create a reactive boundary.
            #[cfg(feature = "profiler")]
            let start = window.window_profiler.begin_view();
            let view = &mut self.view;
            let layout = request_layout_view(
                entity_id,
                self.cached_style.as_ref(),
                window,
                cx,
                &mut |window, cx| render_view(view.take().unwrap(), window, cx),
            );
            #[cfg(feature = "profiler")]
            window.window_profiler.end_view(
                start,
                self.view_type_name,
                crate::profiler::ViewPhase::RequestLayout,
            );
            layout
        } else {
            // Stateless path: isolate subtree via type name (no entity identity).
            request_layout_component(type_name::<V>(), window, cx, &mut |window, cx| {
                render_view(self.view.take().unwrap(), window, cx)
            })
        }
    }

    fn prepaint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        element: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<AnyElement> {
        if let Some(entity_id) = self.entity_id {
            // Stateful path.
            #[cfg(feature = "profiler")]
            let start = window.window_profiler.begin_view();
            let prepainted = prepaint_view(
                entity_id,
                global_id,
                bounds,
                element,
                window,
                cx,
                &mut |window, cx| render_view(self.view.take().unwrap(), window, cx),
            );
            #[cfg(feature = "profiler")]
            window.window_profiler.end_view(
                start,
                self.view_type_name,
                crate::profiler::ViewPhase::Prepaint,
            );
            prepainted
        } else {
            // Stateless path: just prepaint the element.
            prepaint_component(type_name::<V>(), element, window, cx)
        }
    }

    fn paint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        element: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        if let Some(entity_id) = self.entity_id {
            // Stateful path.
            #[cfg(feature = "profiler")]
            let start = window.window_profiler.begin_view();
            paint_view(
                entity_id,
                self.cached_style.is_some(),
                global_id,
                element,
                window,
                cx,
            );
            #[cfg(feature = "profiler")]
            window.window_profiler.end_view(
                start,
                self.view_type_name,
                crate::profiler::ViewPhase::Paint,
            );
        } else {
            // Stateless path: just paint the element.
            paint_component(std::any::type_name::<V>(), element, window, cx);
        }
    }
}

/// A view that renders nothing
pub struct EmptyView;

impl Render for EmptyView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        Empty
    }
}

#[inline(never)]
fn request_layout_view(
    entity_id: EntityId,
    cached_style: Option<&StyleRefinement>,
    window: &mut Window,
    cx: &mut App,
    render: &mut dyn FnMut(&mut Window, &mut App) -> AnyElement,
) -> (LayoutId, Option<AnyElement>) {
    window.with_rendered_view(entity_id, |window| {
        let caching_disabled = window.is_inspector_picking(cx);
        match cached_style {
            Some(style) if !caching_disabled => {
                let mut root_style = Style::default();
                root_style.refine(style);
                let layout_id = window.request_layout(root_style, None, cx);
                (layout_id, None)
            }
            _ => {
                let mut element = render(window, cx);
                let layout_id = element.request_layout(window, cx);
                (layout_id, Some(element))
            }
        }
    })
}

#[inline(never)]
fn request_layout_component(
    name: &'static str,
    window: &mut Window,
    cx: &mut App,
    render: &mut dyn FnMut(&mut Window, &mut App) -> AnyElement,
) -> (LayoutId, Option<AnyElement>) {
    window.with_id(ElementId::from(name), |window| {
        let mut element = render(window, cx);
        let layout_id = element.request_layout(window, cx);
        (layout_id, Some(element))
    })
}

#[inline(never)]
fn prepaint_view(
    entity_id: EntityId,
    global_id: Option<&GlobalElementId>,
    bounds: Bounds<Pixels>,
    element: &mut Option<AnyElement>,
    window: &mut Window,
    cx: &mut App,
    render: &mut dyn FnMut(&mut Window, &mut App) -> AnyElement,
) -> Option<AnyElement> {
    window.set_view_id(entity_id);
    window.with_rendered_view(entity_id, |window| {
        if let Some(mut element) = element.take() {
            element.prepaint(window, cx);
            return Some(element);
        }

        let global_id = global_id.unwrap();
        let caching_disabled = window.is_view_caching_disabled();
        if !caching_disabled && let Some(enclosing) = window.cached_view_stack.last_mut() {
            enclosing.push(global_id.clone());
        }
        window.with_element_state::<ViewElementState, _>(global_id, |element_state, window| {
            let content_mask = window.content_mask();
            let text_style = window.text_style();
            let opacity = window.element_opacity();
            let paint_effects = window.next_frame.scene.paint_effects();
            let rem_size = window.current_rem_size();
            let atlas_evictions = window.sprite_atlas_eviction_generation();

            // Opacity is compared by bits so that a NaN opacity still matches itself
            // and the view keeps using its cache.
            let rendered = window.rendered_frame.generation;
            if let Some(mut element_state) = element_state
                && !caching_disabled
                && !element_state.stale
                && rendered != NEVER_DRAWN
                && element_state.prepainted_in == rendered
                && element_state.painted_in == rendered
                && !window.dirty_views.contains(&entity_id)
                && !window.refreshing
                && !window.a11y.is_active()
                && element_state.cache_key.bounds == bounds
                && element_state.cache_key.content_mask == content_mask
                && element_state.cache_key.text_style == text_style
                && element_state.cache_key.opacity.to_bits() == opacity.to_bits()
                && element_state.cache_key.paint_effects == paint_effects
                && element_state.cache_key.atlas_evictions == atlas_evictions
                && (element_state.cache_key.rem_size == rem_size
                    || !(element_state.rem_dependent
                        || window.deferred_draws_use_rems(PrepaintStateIndex::deferred_draws(
                            &element_state.prepaint_range,
                        ))))
            {
                let prepaint_start = window.prepaint_index();
                let recorded = element_state.prepaint_range.clone();
                window.reuse_prepaint(recorded.clone());
                cx.entities
                    .extend_accessed(element_state.accessed_entities.iter().copied());
                let prepaint_end = window.prepaint_index();
                element_state.prepaint_range = prepaint_start..prepaint_end;
                element_state.prepainted_in = window.next_frame.generation;
                rebase_cached_views(
                    window,
                    &element_state.nested_views,
                    Some((&recorded, &element_state.prepaint_range)),
                    None,
                );
                crate::geometry::restore_rems_read(element_state.rem_dependent);
                let first_hit = window.view_cache_hits.insert(entity_id);
                window.view_cache_hit_log.push((entity_id, first_hit));

                return (None, element_state);
            }

            let rems_outside = crate::geometry::take_rems_read();
            let refreshing = mem::replace(&mut window.refreshing, true);
            let prepaint_start = window.prepaint_index();
            window.cached_view_stack.push(Vec::new());
            let (element, accessed_entities) = cx.detect_accessed_entities(|cx| {
                let mut element = render(window, cx);
                element.layout_as_root(Size::<AvailableSpace>::from(bounds.size), window, cx);
                element.prepaint_at(bounds.origin, window, cx);
                element
            });
            let nested_views: Rc<[GlobalElementId]> =
                window.cached_view_stack.pop().unwrap_or_default().into();

            let prepaint_end = window.prepaint_index();
            window.refreshing = refreshing;
            let rem_dependent = crate::geometry::take_rems_read();
            crate::geometry::restore_rems_read(rems_outside || rem_dependent);

            (
                Some(element),
                ViewElementState {
                    accessed_entities,
                    prepaint_range: prepaint_start..prepaint_end,
                    paint_range: PaintIndex::default()..PaintIndex::default(),
                    painted_effects: paint_effects.clone(),
                    painted_rem_size: rem_size,
                    cache_key: ViewElementCacheKey {
                        bounds,
                        content_mask,
                        text_style,
                        opacity,
                        paint_effects,
                        rem_size,
                        atlas_evictions,
                    },
                    rem_dependent,
                    stale: caching_disabled,
                    nested_views,
                    prepainted_in: window.next_frame.generation,
                    painted_in: NEVER_DRAWN,
                },
            )
        })
    })
}

pub(crate) fn rebase_cached_views(
    window: &mut Window,
    cached_views: &[GlobalElementId],
    prepaint: Option<(&Range<PrepaintStateIndex>, &Range<PrepaintStateIndex>)>,
    paint: Option<(&Range<PaintIndex>, &Range<PaintIndex>, &[(usize, isize)])>,
) {
    let prepaint = prepaint.map(|(recorded, replayed)| {
        let exact = PrepaintStateIndex::rebased(&recorded.end, &recorded.start, &replayed.start)
            .as_ref()
            == Some(&replayed.end);
        (recorded.start.clone(), replayed.start.clone(), exact)
    });
    let paint = paint.map(|(recorded, replayed, drift)| {
        let exact = PaintIndex::replayed_one_to_one_besides_the_scene(recorded, replayed);
        (recorded.start.clone(), replayed.start.clone(), exact, drift)
    });
    let rendered = window.rendered_frame.generation;
    let drawing = window.next_frame.generation;
    let mut pending = cached_views.to_vec();
    while let Some(global_id) = pending.pop() {
        let key = (global_id, TypeId::of::<ViewElementState>());
        let Some(element_state) = window
            .rendered_frame
            .element_states
            .get_mut(&key)
            .and_then(|state| state.inner.downcast_mut::<Option<ViewElementState>>())
            .and_then(Option::as_mut)
        else {
            continue;
        };
        if let Some((from, to, exact)) = &prepaint {
            let rebased = (*exact && element_state.prepainted_in == rendered)
                .then(|| {
                    crate::window::rebased_range(
                        &element_state.prepaint_range,
                        from,
                        to,
                        PrepaintStateIndex::rebased,
                    )
                })
                .flatten();
            match rebased {
                Some(range) => {
                    element_state.prepaint_range = range;
                    element_state.prepainted_in = drawing;
                }
                None => element_state.stale = true,
            }
        }
        if let Some((from, to, exact, drift)) = &paint {
            let rebased = (*exact && element_state.painted_in == rendered)
                .then(|| {
                    let range = &element_state.paint_range;
                    Some(
                        range.start.rebased_through_replay(from, to, drift)?
                            ..range.end.rebased_through_replay(from, to, drift)?,
                    )
                })
                .flatten();
            match rebased {
                Some(range) => {
                    element_state.paint_range = range;
                    element_state.painted_in = drawing;
                }
                None => element_state.stale = true,
            }
        }
        pending.extend(element_state.nested_views.iter().cloned());
    }
}

#[inline(never)]
fn prepaint_component(
    name: &'static str,
    element: &mut Option<AnyElement>,
    window: &mut Window,
    cx: &mut App,
) -> Option<AnyElement> {
    window.with_id(ElementId::from(name), |window| {
        element.as_mut().unwrap().prepaint(window, cx);
    });
    Some(element.take().unwrap())
}

#[inline(never)]
fn paint_view(
    entity_id: EntityId,
    cached: bool,
    global_id: Option<&GlobalElementId>,
    element: &mut Option<AnyElement>,
    window: &mut Window,
    cx: &mut App,
) {
    window.with_rendered_view(entity_id, |window| {
        let caching_disabled = window.is_inspector_picking(cx);
        let capturing = window.is_view_caching_disabled();
        if cached && !caching_disabled {
            window.with_element_state::<ViewElementState, _>(
                global_id.unwrap(),
                |element_state, window| {
                    let mut element_state = element_state.unwrap();

                    if capturing {
                        if let Some(element) = element {
                            let refreshing = mem::replace(&mut window.refreshing, true);
                            let ((), accessed_entities) =
                                cx.detect_accessed_entities(|cx| element.paint(window, cx));
                            element_state.accessed_entities.extend(accessed_entities);
                            window.refreshing = refreshing;
                        } else {
                            window.reuse_paint(element_state.paint_range.clone());
                        }
                        element_state.stale = true;
                        return ((), element_state);
                    }

                    let paint_start = window.paint_index();
                    let opacity = window.element_opacity();
                    let paint_effects = window.next_frame.scene.paint_effects();
                    let rem_size = window.current_rem_size();

                    // Prepaint can only predict the opacity paint applies: an ancestor's
                    // hover or drag-over style depends on this frame's hit test, which
                    // isn't known until prepaint finishes. The key records what was
                    // actually painted, and output replayed under a different opacity is
                    // redrawn on the next frame.
                    if let Some(element) = element {
                        let rems_outside = crate::geometry::take_rems_read();
                        let refreshing = mem::replace(&mut window.refreshing, true);
                        let ((), accessed_entities) =
                            cx.detect_accessed_entities(|cx| element.paint(window, cx));
                        element_state.accessed_entities.extend(accessed_entities);
                        window.refreshing = refreshing;
                        let rems_read = crate::geometry::take_rems_read();
                        element_state.rem_dependent |= rems_read;
                        crate::geometry::restore_rems_read(rems_outside || rems_read);
                        element_state.cache_key.opacity = opacity;
                        element_state.painted_effects = paint_effects;
                        element_state.painted_rem_size = rem_size;
                    } else {
                        crate::geometry::restore_rems_read(element_state.rem_dependent);
                        let recorded = element_state.paint_range.clone();
                        window.reuse_paint(recorded.clone());
                        let replayed = paint_start.clone()..window.paint_index();
                        let drift = mem::take(&mut window.scene_replay_drift);
                        rebase_cached_views(
                            window,
                            &element_state.nested_views,
                            None,
                            Some((&recorded, &replayed, &drift)),
                        );
                        window.scene_replay_drift = drift;
                        let replayed_under_other_effects = element_state.painted_effects
                            != paint_effects
                            || (element_state.rem_dependent
                                && element_state.painted_rem_size != rem_size);
                        element_state.stale |= replayed_under_other_effects;
                        if replayed_under_other_effects
                            || element_state.cache_key.opacity.to_bits() != opacity.to_bits()
                        {
                            window.request_animation_frame();
                        }
                    }

                    let paint_end = window.paint_index();
                    element_state.paint_range = paint_start..paint_end;
                    element_state.painted_in = window.next_frame.generation;

                    ((), element_state)
                },
            )
        } else {
            element.as_mut().unwrap().paint(window, cx);
        }
    });
}

#[inline(never)]
fn paint_component(
    name: &'static str,
    element: &mut Option<AnyElement>,
    window: &mut Window,
    cx: &mut App,
) {
    window.with_id(ElementId::Name(name.into()), |window| {
        element.as_mut().unwrap().paint(window, cx);
    });
}

pub(crate) fn invalidate_view_states(window: &mut Window, keys: &[(GlobalElementId, TypeId)]) {
    let view_state = TypeId::of::<ViewElementState>();
    for key in keys.iter().filter(|(_, type_id)| *type_id == view_state) {
        if let Some(element_state) = window
            .next_frame
            .element_states
            .get_mut(key)
            .and_then(|state| state.inner.downcast_mut::<Option<ViewElementState>>())
            .and_then(Option::as_mut)
        {
            element_state.stale = true;
        }
    }
}

impl Window {
    /// Whether the cached view `view` reused its cache in this frame, rather than rendering or not being drawn.
    pub fn view_cache_hit(&self, view: EntityId) -> bool {
        self.view_cache_hits.contains(&view)
    }

    /// Makes the cached view `view` miss its cache in the frame being drawn, without scheduling another frame.
    pub fn invalidate_view_cache(&mut self, view: EntityId) {
        self.mark_view_dirty(view);
    }
}

#[cfg(test)]
mod cache_tests;
