//! A single LG HDMI pipeline on an SDL exported hardware-video surface.
//! The bus is owned for the lifetime of the pipeline. No root shell, copies,
//! video decoding or per-frame capture. Every LS2 call is asynchronous.
use crate::{luna::Bus, platform, raster::{Size, Viewport}, state::Rect};
use serde_json::{Value, json};
use std::{ffi::{CStr, CString, c_char}, time::{Duration, Instant}, io::Write};

const UTP: &str = "luna://com.webos.service.utp.extinputs/";
#[repr(C)]
struct SdlRect { x: i32, y: i32, w: i32, h: i32 }
#[link(name="SDL2")]
unsafe extern "C" {
    fn SDL_webOSCreateExportedWindow(kind: i32) -> *const c_char;
    fn SDL_webOSGetPanelResolution(w: *mut i32,h: *mut i32) -> i32;
    fn SDL_webOSSetExportedWindow(id: *const c_char, src: *mut SdlRect, dst: *mut SdlRect) -> i32;
    fn SDL_webOSExportedSetCropRegion(id: *const c_char, org: *mut SdlRect, src: *mut SdlRect, dst: *mut SdlRect) -> i32;
    fn SDL_webOSDestroyExportedWindow(id: *const c_char);
}
fn log(s: &str) {
    eprintln!("HDMI preview: {s}");
    let dir = std::path::Path::new("/media/developer").join(platform::APP_ID);
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("hdmi-preview.log")) {
        let _ = writeln!(file, "{s}");
    }
}
fn uri(method: &str) -> String { format!("{UTP}{method}") }
fn success(v: &Value) -> bool { v.get("returnValue").and_then(Value::as_bool)==Some(true) }
fn scaled(r:Rect,w:u32,h:u32) -> SdlRect {
    let v=Viewport::new(Size::new(w,h));
    let left=v.x+(r.x*v.scale).round() as i32;
    let top=v.y+(r.y*v.scale).round() as i32;
    let right=v.x+((r.x+r.w)*v.scale).round() as i32;
    let bottom=v.y+((r.y+r.h)*v.scale).round() as i32;
    SdlRect { x:left,y:top,w:right-left,h:bottom-top }
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Target { pub port:u8, pub rect:Rect, pub sound:bool }
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase { Opening, Switching, Active, RestoringAudio, Closing, Failed }

// Use a separate short-lived LS2 connection per auxiliary request so a
// delayed HDMI format or audio reply can never be confused with open/close.
struct AuxCall {
    bus:Bus,
    until:Instant,
}
impl AuxCall {
    fn start(method:&str,payload:Value)->Result<Self,String> {
        let mut bus=Bus::open()?;
        bus.subscribe(&uri(method),&payload)?;
        Ok(Self {bus,until:Instant::now()+Duration::from_millis(1200)})
    }
    fn poll(&mut self)->Option<Result<Value,String>> {
        if let Some(event)=self.bus.pump().into_iter().next() {return Some(Ok(event))}
        if Instant::now()>=self.until {return Some(Err("request timed out".into()))}
        None
    }
}

struct Session {
    bus: Option<Bus>,
    window: CString,
    target: Target,
    phase: Phase,
    pipeline: Option<String>,
    until: Instant,
    window_size:(u32,u32),
    placement_ok:bool,
    source_size:Option<(i32,i32)>,
    info_call:Option<AuxCall>,
    info_next:Instant,
    audio_call:Option<(bool,AuxCall)>,
    audio_next:Instant,
    muted:bool,
    mute_attempted:bool,
}
impl Session {
    fn new(target:Target, window_size:(u32,u32)) -> Result<Self,String> {
        let bus=Bus::open()?;
        // SDL's API returns a borrowed string; copy it before the next SDL call.
        let ptr=unsafe{SDL_webOSCreateExportedWindow(0)};
        if ptr.is_null() {return Err("SDL refused to create a hardware window".into())}
        let window=unsafe{CStr::from_ptr(ptr)}.to_owned();
        if window.to_bytes().is_empty() {return Err("SDL returned an empty window ID".into())}
        let mut s=Self {bus:Some(bus),window,target,phase:Phase::Opening,pipeline:None,
            until:Instant::now()+Duration::from_secs(6),window_size,placement_ok:false,
            source_size:None,info_call:None,info_next:Instant::now(),
            audio_call:None,audio_next:Instant::now(),muted:false,mute_attempted:false};
        s.place(window_size, true);
        let window_id=s.window.to_string_lossy();
        let payload=json!({"inputSourceType":"HDMI","options":{"appId":platform::APP_ID,"windowId":window_id,"windowType":"NormalWindow"}});
        log(&format!("opening HDMI {} on {}",target.port,window_id));
        if let Some(bus)=s.bus.as_mut() {bus.subscribe(&uri("open"),&payload)?;}
        Ok(s)
    }
    fn place(&mut self,window_size:(u32,u32), diagnostic:bool) {
        self.window_size=window_size;
        let (mut pw,mut ph)=(1920,1080);
        unsafe{SDL_webOSGetPanelResolution(&mut pw,&mut ph);}
        if pw<=0||ph<=0 {pw=1920;ph=1080;}
        let mut panel_src=SdlRect{x:0,y:0,w:pw,h:ph};
        let mut panel_dst=scaled(self.target.rect,pw as u32,ph as u32);
        // Until the first format reply, the panel dimensions are the safest
        // fallback. getVideoInfo supplies the actual incoming HDMI size.
        let (sw,sh)=self.source_size.unwrap_or((pw,ph));
        let mut org=SdlRect{x:0,y:0,w:sw,h:sh};
        let mut src=SdlRect{x:0,y:0,w:sw,h:sh};
        let mut dest=scaled(self.target.rect,window_size.0,window_size.1);
        let (a,b)=unsafe{
            (SDL_webOSSetExportedWindow(self.window.as_ptr(),&mut panel_src,&mut panel_dst),
            SDL_webOSExportedSetCropRegion(self.window.as_ptr(),&mut org,&mut src,&mut dest))
        };
        self.placement_ok=a!=0 && b!=0;
        if diagnostic || !self.placement_ok {
            log(&format!("placement set={a} crop={b} panel={pw}x{ph} rect={},{} {}x{}",panel_dst.x,panel_dst.y,panel_dst.w,panel_dst.h));
        }
    }
    fn audio_request(&mut self,mute:bool)->Result<(),String> {
        let id=self.pipeline.as_ref().ok_or("no active HDMI pipeline")?;
        let call=AuxCall::start("setAudioMute",json!({"pipelineId":id,
            "isMuteOn":mute,"muteOwner":platform::APP_ID}))?;
        if mute {self.mute_attempted=true;}
        self.audio_call=Some((mute,call));
        Ok(())
    }
    fn auxiliary_tick(&mut self) {
        // Only one in-flight call of each type. Drop the LS2 handle after its
        // reply/timeout, independently of the long-lived pipeline connection.
        if let Some(result)=self.info_call.as_mut().and_then(AuxCall::poll) {
            self.info_call=None;
            self.info_next=Instant::now()+Duration::from_secs(5);
            if self.phase==Phase::Active {
                if let Ok(event)=result {
                    if success(&event) {
                        let video=&event["videoInfo"]["video"];
                        let w=video["width"].as_i64().unwrap_or(0);
                        let h=video["height"].as_i64().unwrap_or(0);
                        if (1..=8192).contains(&w)&&(1..=8192).contains(&h) {
                            let size=(w as i32,h as i32);
                            if self.source_size!=Some(size) {
                                self.source_size=Some(size);
                                log(&format!("HDMI source {}x{} frameRate={}",w,h,video["frameRate"]));
                                self.place(self.window_size,true);
                                if !self.placement_ok {self.phase=Phase::Failed;}
                            }
                        }
                    } else {log(&format!("getVideoInfo failed: {event}"));}
                } else {log("getVideoInfo timed out");}
            }
        }
        if self.phase==Phase::Active && self.info_call.is_none() && Instant::now()>=self.info_next {
            self.info_next=Instant::now()+Duration::from_secs(5);
            if let Some(id)=&self.pipeline {
                match AuxCall::start("getVideoInfo",json!({"pipelineId":id})) {
                    Ok(call)=>self.info_call=Some(call),
                    Err(e)=>log(&format!("getVideoInfo: {e}")),
                }
            }
        }
        if let Some((wanted,result))=self.audio_call.as_mut().and_then(|(wanted,call)|
            call.poll().map(|result|(*wanted,result))) {
            self.audio_call=None;
            let ok=match result {
                Ok(event)=>{log(&format!("audio mute={wanted} reply {event}"));success(&event)}
                Err(e)=>{log(&format!("audio mute={wanted}: {e}"));false}
            };
            if ok {
                self.muted=wanted;
                if !wanted {self.mute_attempted=false;}
            }
            self.audio_next=Instant::now()+if ok {Duration::ZERO} else {Duration::from_secs(10)};
            if self.phase==Phase::RestoringAudio && !wanted {
                // Never apply a TV-wide mute. Restore only our pipeline before
                // closing, even if the service refuses the restoration.
                self.begin_close();
                return;
            }
        }
        if self.phase==Phase::Active && self.audio_call.is_none() && Instant::now()>=self.audio_next
            && self.muted==self.target.sound {
            let wanted=!self.target.sound;
            if let Err(e)=self.audio_request(wanted) {
                log(&format!("setAudioMute: {e}"));
                self.audio_next=Instant::now()+Duration::from_secs(10);
            }
        }
        if self.phase==Phase::RestoringAudio {
            if Instant::now()>=self.until {
                log("audio restoration deadline reached; closing pipeline");
                self.begin_close();
            } else if self.audio_call.is_none() {
                if let Err(e)=self.audio_request(false) {
                    log(&format!("audio restore: {e}"));
                    self.begin_close();
                }
            }
        }
    }
    fn stop(&mut self) {
        if matches!(self.phase,Phase::RestoringAudio|Phase::Closing) {return}
        self.info_call=None;
        if self.mute_attempted && self.pipeline.is_some() {
            self.phase=Phase::RestoringAudio;
            self.until=Instant::now()+Duration::from_millis(2600);
        } else {self.begin_close();}
    }
    fn begin_close(&mut self) {
        self.audio_call=None;
        self.phase=Phase::Closing;
        self.until=Instant::now()+Duration::from_millis(1500);
        if let (Some(id),Some(bus))=(&self.pipeline,self.bus.as_mut()) {
            if let Err(e)=bus.subscribe(&uri("close"),&json!({"pipelineId":id})) {log(&format!("close: {e}"));self.until=Instant::now();}
        } else { self.until=Instant::now(); }
    }
    fn tick(&mut self) -> bool {
        let events=self.bus.as_mut().map(Bus::pump).unwrap_or_default();
        for event in events {
            match self.phase {
                Phase::Opening => {
                    log(&format!("open reply {event}"));
                    if success(&event) && let Some(id)=event.get("pipelineId").and_then(Value::as_str) {
                        self.pipeline=Some(id.to_owned());
                        self.phase=Phase::Switching;
                        self.until=Instant::now()+Duration::from_secs(6);
                        if let Some(bus)=self.bus.as_mut() {
                            if let Err(e)=bus.subscribe(&uri("switchExternalInput"),&json!({"pipelineId":id,"portId":self.target.port})) {log(&e);self.phase=Phase::Failed;}
                        }
                    } else {self.phase=Phase::Failed;}
                }
                Phase::Switching => {
                    log(&format!("switch reply {event}"));
                    if success(&event) {
                        self.phase=Phase::Active;
                        self.place(self.window_size, true);
                        if !self.placement_ok {self.phase=Phase::Failed;}
                    } else {self.phase=Phase::Failed;}
                }
                Phase::Closing => {log(&format!("close reply {event}"));return false;}
                Phase::Active | Phase::RestoringAudio | Phase::Failed => {}
            }
        }
        self.auxiliary_tick();
        if Instant::now()>=self.until {
            match self.phase {
                Phase::Opening | Phase::Switching => {log("HDMI pipeline request timed out");self.phase=Phase::Failed;}
                Phase::Closing => return false,
                _=>{}
            }
        }
        true
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        // Disconnect first: LG releases the pipeline when its LS2 client goes
        // away, even when the explicit close reply was delayed.
        self.info_call.take();
        self.audio_call.take();
        self.bus.take();
        unsafe{SDL_webOSDestroyExportedWindow(self.window.as_ptr());}
        log("HDMI exported window released");
    }
}

pub struct Controller {
    session:Option<Session>,
    failed:Option<(u8,Instant)>,
    pending:Option<(u8,Instant)>,
    last_blocked:Option<&'static str>,
}
impl Controller {
    pub fn new()->Self {Self{session:None,failed:None,pending:None,last_blocked:None}}
    pub fn update(&mut self,request:Result<Target,&'static str>,window_size:(u32,u32))->Option<Rect> {
        let blocked=request.as_ref().err().copied();
        if blocked!=self.last_blocked {
            match blocked {
                Some(reason)=>log(&format!("preview paused: {reason}")),
                None=>log("preview eligible on Home"),
            }
            self.last_blocked=blocked;
        }
        let desired=request.ok();
        if let Some(s)=self.session.as_mut() {
            if s.phase==Phase::Failed {
                self.failed=Some((s.target.port,Instant::now()));
                s.stop();
            } else if !matches!(s.phase,Phase::Closing|Phase::RestoringAudio) {
                match desired {
                    Some(target) if target.port==s.target.port=>{
                        // Resize or move the existing plane: a rectangle change
                        // must never be interpreted as a new HDMI input.
                        let a=s.target.rect;
                        let b=target.rect;
                        let moved=(a.x-b.x).abs()>=0.5 || (a.y-b.y).abs()>=0.5
                            || (a.w-b.w).abs()>=0.5 || (a.h-b.h).abs()>=0.5;
                        s.target.sound=target.sound;
                        if moved || s.window_size!=window_size {
                            s.target=target;
                            s.place(window_size, false);
                            if !s.placement_ok {s.phase=Phase::Failed;}
                        }
                    }
                    _=>s.stop(),
                }
            }
            if !s.tick() {self.session=None;}
        }
        if let Some(target)=desired {
            if self.pending.map(|p|p.0)!=Some(target.port) {self.pending=Some((target.port,Instant::now()));}
            if self.session.is_none()
                && self.pending.is_some_and(|p|p.1.elapsed()>=Duration::from_millis(300))
                && !self.failed.is_some_and(|p|p.0==target.port && p.1.elapsed()<Duration::from_secs(15))
            {
                match Session::new(target,window_size) {
                    Ok(s)=> self.session=Some(s),
                    Err(e)=>{log(&e);self.failed=Some((target.port,Instant::now()));}
                }
            }
        } else {self.pending=None;self.failed=None;}
        self.session.as_ref().filter(|s|s.phase==Phase::Active&&s.placement_ok&&desired.is_some_and(|t|t.port==s.target.port)).map(|s|s.target.rect)
    }
    pub fn shutdown(&mut self) {
        if let Some(s)=self.session.as_mut() {
            s.stop();
            let until=Instant::now()+Duration::from_millis(if s.phase==Phase::RestoringAudio {3000} else {500});
            while s.tick()&&Instant::now()<until {std::thread::sleep(Duration::from_millis(10));}
        }
        self.session=None;
    }
}
impl Drop for Controller {fn drop(&mut self){self.shutdown();}}

// Clear only the final widget video rectangle. Everything else remains
// opaque and drawn by Luma's existing renderer.
pub fn uncover(rect:Rect,width:u32,height:u32) {
    let r=scaled(rect,width,height);
    if r.w<=0||r.h<=0 {return}
    unsafe {
        gl::Enable(gl::SCISSOR_TEST);
        gl::Scissor(r.x,height as i32-r.y-r.h,r.w,r.h);
        gl::ColorMask(gl::TRUE,gl::TRUE,gl::TRUE,gl::TRUE);
        gl::ClearColor(0.,0.,0.,0.);
        gl::Clear(gl::COLOR_BUFFER_BIT);
        gl::Disable(gl::SCISSOR_TEST);
    }
}
