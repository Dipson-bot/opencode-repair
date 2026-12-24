//! The window, drawn by the processor. The graphics card would pull its driver into this small app (about 70 MB on
//! Intel), and does not work at all on many virtual machines and remote desktops.

use egui_winit::winit;
use egui_software_backend::{BufferMutRef, ColorFieldOrder, EguiSoftwareRender};
use std::num::NonZeroU32;
use std::rc::Rc;
use std::time::{Duration, Instant};
use winit::application::ApplicationHandler;
use winit::event::{StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::window::{Window, WindowId};

/// No graphics card means nothing else limits how often an animation is drawn.
const FRAME: Duration = Duration::from_millis(16);

pub trait App {
    fn ui(&mut self, ui: &mut egui::Ui);
}

enum Event {
    /// The app asked for a new frame, possibly from the background thread.
    Repaint(Instant),
    Access(egui_winit::accesskit_winit::Event),
}

impl From<egui_winit::accesskit_winit::Event> for Event {
    fn from(e: egui_winit::accesskit_winit::Event) -> Self {
        Event::Access(e)
    }
}

struct Open {
    window: Rc<Window>,
    surface: softbuffer::Surface<Rc<Window>, Rc<Window>>,
    input: egui_winit::State,
    render: EguiSoftwareRender,
    info: egui::ViewportInfo,
}

struct Shell<A> {
    ctx: egui::Context,
    builder: egui::ViewportBuilder,
    proxy: EventLoopProxy<Event>,
    app: A,
    open: Option<Open>,
    next: Option<Instant>,
    last: Instant,
    error: Option<String>,
}

pub fn run<A: App>(builder: egui::ViewportBuilder, app: impl FnOnce(&egui::Context) -> A) -> Result<(), String> {
    let events = EventLoop::<Event>::with_user_event().build().map_err(|e| e.to_string())?;
    let ctx = egui::Context::default();
    let proxy = events.create_proxy();
    let wake = std::sync::Mutex::new(events.create_proxy());
    ctx.set_request_repaint_callback(move |info| {
        if let Some(at) = Instant::now().checked_add(info.delay) {
            let _ = wake.lock().unwrap().send_event(Event::Repaint(at));
        }
    });
    let app = app(&ctx);
    let mut shell = Shell { ctx, builder, proxy, app, open: None, next: None, last: Instant::now(), error: None };
    events.run_app(&mut shell).map_err(|e| e.to_string())?;
    shell.error.map_or(Ok(()), Err)
}

impl<A: App> Shell<A> {
    fn schedule(&mut self, at: Instant) {
        let at = at.max(self.last + FRAME);
        self.next = Some(self.next.map_or(at, |n| n.min(at)));
    }

    fn start(&mut self, events: &ActiveEventLoop) -> Result<Open, String> {
        // Hidden until the first frame is drawn, so no empty window flashes; screen readers also need this order.
        let window = egui_winit::create_window(&self.ctx, events, &self.builder.clone().with_visible(false)).map_err(|e| e.to_string())?;
        let window = Rc::new(window);
        let screen = softbuffer::Context::new(window.clone()).map_err(|e| e.to_string())?;
        let surface = softbuffer::Surface::new(&screen, window.clone()).map_err(|e| e.to_string())?;
        let scale = Some(window.scale_factor() as f32);
        let mut input = egui_winit::State::new(self.ctx.clone(), egui::ViewportId::ROOT, events, scale, window.theme(), None);
        input.init_accesskit(events, &window, self.proxy.clone());
        window.set_visible(true);
        window.request_redraw();
        let render = EguiSoftwareRender::new(ColorFieldOrder::Bgra).with_caching(false);
        Ok(Open { window, surface, input, render, info: Default::default() })
    }

    fn draw(&mut self, events: &ActiveEventLoop) {
        let Some(w) = &mut self.open else { return };
        self.next = None;
        self.last = Instant::now();
        egui_winit::update_viewport_info(&mut w.info, &self.ctx, &w.window, false);
        let mut raw = w.input.take_egui_input(&w.window);
        raw.viewports.insert(egui::ViewportId::ROOT, w.info.clone());
        let out = self.ctx.run_ui(raw, |ui| self.app.ui(ui));
        w.input.handle_platform_output(&w.window, out.platform_output);
        if let Some(view) = out.viewport_output.get(&egui::ViewportId::ROOT) {
            let mut actions = Default::default();
            egui_winit::process_viewport_commands(&self.ctx, &mut w.info, view.commands.clone(), &w.window, &mut actions);
            self.next = Instant::now().checked_add(view.repaint_delay).map(|at| at.max(self.last + FRAME));
        }

        let size = w.window.inner_size();
        let shapes = self.ctx.tessellate(out.shapes, out.pixels_per_point);
        let (Some(width), Some(height)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else {
            // Minimised. New letters still have to reach the renderer, or they stay blank later.
            let mut one = [[0u8; 4]];
            w.render.render(&mut BufferMutRef::new(&mut one, 1, 1), &[], &out.textures_delta, out.pixels_per_point);
            return;
        };
        let result = w.surface.resize(width, height).and_then(|_| {
            let mut buffer = w.surface.buffer_mut()?;
            buffer.fill(0);
            // SAFETY: u32 and [u8; 4] have the same size, and [u8; 4] needs less alignment.
            let pixels = unsafe { std::slice::from_raw_parts_mut(buffer.as_mut_ptr().cast::<[u8; 4]>(), buffer.len()) };
            let mut target = BufferMutRef::new(pixels, size.width as usize, size.height as usize);
            w.render.render(&mut target, &shapes, &out.textures_delta, out.pixels_per_point);
            w.window.pre_present_notify();
            buffer.present()
        });
        if let Err(e) = result {
            self.error = Some(e.to_string());
            events.exit();
        }
    }
}

impl<A: App> ApplicationHandler<Event> for Shell<A> {
    fn resumed(&mut self, events: &ActiveEventLoop) {
        if self.open.is_none() {
            match self.start(events) {
                Ok(open) => self.open = Some(open),
                Err(e) => {
                    self.error = Some(e);
                    events.exit();
                }
            }
        }
    }

    fn new_events(&mut self, _: &ActiveEventLoop, _: StartCause) {
        if let (Some(at), Some(w)) = (self.next, &self.open) {
            if at <= Instant::now() {
                self.next = None;
                w.window.request_redraw();
            }
        }
    }

    fn user_event(&mut self, _: &ActiveEventLoop, event: Event) {
        let Some(w) = &mut self.open else { return };
        match event {
            Event::Repaint(at) => self.schedule(at),
            Event::Access(e) => {
                use egui_winit::accesskit_winit::WindowEvent as Access;
                match e.window_event {
                    Access::InitialTreeRequested => self.ctx.enable_accesskit(),
                    Access::ActionRequested(request) => w.input.on_accesskit_action_request(request),
                    Access::AccessibilityDeactivated => self.ctx.disable_accesskit(),
                }
                self.schedule(Instant::now());
            }
        }
    }

    fn window_event(&mut self, events: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        let Some(w) = &mut self.open else { return };
        match event {
            WindowEvent::RedrawRequested => return self.draw(events),
            WindowEvent::CloseRequested => return events.exit(),
            _ => {}
        }
        // A new size is drawn at once, or the window shows stale edges while it is dragged.
        if matches!(event, WindowEvent::Resized(_)) {
            w.window.request_redraw();
        }
        if w.input.on_window_event(&w.window, &event).repaint {
            self.schedule(Instant::now());
        }
    }

    fn about_to_wait(&mut self, events: &ActiveEventLoop) {
        // Sleep until something happens or the next frame is due.
        events.set_control_flow(self.next.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
    }
}
