use super::{DllCanUnloadNow, DllGetClassObject, c_void};
use isocast_ipc::{LocalListener, LocalStream};
use isocast_vcam_wire::{Header, Mode, destination};
use std::io::Write;
use std::os::windows::ffi::OsStrExt;
use std::ptr;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{
    CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_INVALIDARG, E_NOTIMPL, FreeLibrary,
    HMODULE, S_FALSE, S_OK,
};
use windows::Win32::Media::KernelStreaming::{IKsControl, PINNAME_VIDEO_CAPTURE};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize, IClassFactory,
};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::core::{BOOL, GUID, IUnknown, Interface, PCWSTR, s};

const CLASS: GUID = GUID::from_u128(0xc9bc65a0_59cf_4b19_a954_b01071a359b8);
const LIMIT: Duration = Duration::from_secs(5);
const Y: usize = 1280 * 720;
type GetClass = unsafe extern "system" fn(*const c_void, *const c_void, *mut *mut c_void) -> i32;
type CanUnload = unsafe extern "system" fn() -> i32;

// CI loads the actual cdylib. A standalone cargo test can run the same
// entry points linked into the test binary without installing a camera.
fn exports() -> (GetClass, CanUnload, Option<HMODULE>) {
    let Some(path) = std::env::var_os("ISOCAST_TEST_MF_DLL") else {
        return (DllGetClassObject, DllCanUnloadNow, None);
    };
    let path = std::fs::canonicalize(path).unwrap();
    let name: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: the full path is NUL-terminated, both names have standard COM
    // signatures and the caller retains the module until all releases finish.
    unsafe {
        let module =
            LoadLibraryExW(PCWSTR(name.as_ptr()), None, LOAD_LIBRARY_SEARCH_SYSTEM32).unwrap();
        let factory = GetProcAddress(module, s!("DllGetClassObject")).unwrap();
        let unload = GetProcAddress(module, s!("DllCanUnloadNow")).unwrap();
        (
            std::mem::transmute::<unsafe extern "system" fn() -> isize, GetClass>(factory),
            std::mem::transmute::<unsafe extern "system" fn() -> isize, CanUnload>(unload),
            Some(module),
        )
    }
}

fn next_event(queue: &IMFMediaEventGenerator) -> IMFMediaEvent {
    let deadline = Instant::now() + LIMIT;
    loop {
        // SAFETY: the MF session and event generator outlive this call.
        unsafe {
            match queue.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                Ok(event) => {
                    assert_eq!(event.GetStatus().unwrap(), S_OK);
                    return event;
                }
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE && Instant::now() < deadline => {
                    std::thread::park_timeout(Duration::from_millis(2));
                }
                Err(e) => panic!("waiting for an MF event: {e}"),
            }
        }
    }
}

fn event(queue: &IMFMediaEventGenerator, expected: MF_EVENT_TYPE) -> IMFMediaEvent {
    let event = next_event(queue);
    // SAFETY: the event is retained for the duration of the call.
    assert_eq!(unsafe { event.GetType().unwrap() }, expected.0 as u32);
    event
}

fn object<T: Interface>(queue: &IMFMediaEventGenerator, expected: MF_EVENT_TYPE) -> T {
    // SAFETY: GetValue returns an owned variant. QueryInterface retains the
    // object independently of both the event and its variant.
    let value = unsafe { event(queue, expected).GetValue().unwrap() };
    IUnknown::try_from(&value).unwrap().cast().unwrap()
}

fn sample(stream: &IMFMediaStream2, last: &mut i64) -> (IMFSample, Vec<u8>) {
    let sample: IMFSample = object(stream, MEMediaSample);
    // SAFETY: the MF sample owns its buffer. Copy only the valid range while
    // locked and release the lock before returning the sample.
    unsafe {
        let pts = sample.GetSampleTime().unwrap();
        assert!(pts > *last);
        assert!(matches!(
            sample.GetSampleDuration().unwrap(),
            333_333 | 333_334
        ));
        assert_eq!(sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap(), 1);
        *last = pts;
        assert_eq!(sample.GetBufferCount().unwrap(), 1);
        let buffer = sample.GetBufferByIndex(0).unwrap();
        let mut ptr = ptr::null_mut();
        let mut size = 0;
        buffer.Lock(&mut ptr, None, Some(&mut size)).unwrap();
        assert_eq!(size as usize, Y * 3 / 2);
        let pixels = std::slice::from_raw_parts(ptr, size as usize).to_vec();
        buffer.Unlock().unwrap();
        (sample, pixels)
    }
}

fn expect_picture(stream: &IMFMediaStream2, last: &mut i64, expected: &[u8]) {
    let deadline = Instant::now() + LIMIT;
    loop {
        // SAFETY: the stream is running and no token is required.
        unsafe { stream.RequestSample(None).unwrap() };
        if sample(stream, last).1 == expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "expected NV12 picture never arrived"
        );
    }
}

fn send(pipe: &mut LocalStream, sequence: u64, repeated: bool, pixels: &[u8]) {
    let header = Header {
        mode: Mode::new(1280, 720, 30).unwrap(),
        sequence,
        repeated,
        source_ns: if repeated { 7 } else { 12 },
        delivery_ns: sequence as i64 + 20,
    };
    pipe.set_write_timeout(Some(LIMIT)).unwrap();
    pipe.write_all(&header.encode()).unwrap();
    pipe.write_all(pixels).unwrap();
}

fn activate(get_class: GetClass, unload: CanUnload) -> IMFMediaSourceEx {
    // SAFETY: the test owns this COM apartment and MF session. All calls use
    // live interface references and caller-owned output slots of the SDK type.
    unsafe {
        assert_eq!(unload(), S_OK.0);
        let mut raw = ptr::null_mut();
        let iid = ptr::from_ref(&IClassFactory::IID).cast();
        let wrong = GUID::zeroed();
        assert_eq!(
            get_class(ptr::from_ref(&wrong).cast(), iid, &mut raw),
            CLASS_E_CLASSNOTAVAILABLE.0
        );
        assert!(raw.is_null());
        assert_eq!(
            get_class(ptr::from_ref(&CLASS).cast(), iid, &mut raw),
            S_OK.0
        );
        let factory = IClassFactory::from_raw(raw);
        assert_eq!(unload(), S_FALSE.0);
        factory.LockServer(true).unwrap();
        drop(factory);
        assert_eq!(unload(), S_FALSE.0);
        assert_eq!(
            get_class(ptr::from_ref(&CLASS).cast(), iid, &mut raw),
            S_OK.0
        );
        let factory = IClassFactory::from_raw(raw);
        factory.LockServer(false).unwrap();
        let outer: IUnknown = factory.cast().unwrap();
        assert_eq!(
            factory
                .CreateInstance::<_, IMFActivate>(&outer)
                .unwrap_err()
                .code(),
            CLASS_E_NOAGGREGATION
        );
        drop(outer);
        let activation: IMFActivate = factory.CreateInstance(None).unwrap();
        drop(factory);
        activation.SetUINT32(&CLASS, 42).unwrap();
        let source: IMFMediaSourceEx = activation.ActivateObject().unwrap();
        assert_eq!(activation.DetachObject().unwrap_err().code(), E_NOTIMPL);
        assert_eq!(activation.ShutdownObject().unwrap_err().code(), E_NOTIMPL);
        drop(activation);
        assert_eq!(
            source
                .GetSourceAttributes()
                .unwrap()
                .GetUINT32(&CLASS)
                .unwrap(),
            42
        );
        source.cast::<IKsControl>().unwrap();
        source.cast::<IMFGetService>().unwrap();
        assert_eq!(
            source.GetCharacteristics().unwrap(),
            MFMEDIASOURCE_IS_LIVE.0 as u32
        );
        let mut input = u32::MAX;
        let mut usage = MFSampleAllocatorUsage::default();
        source
            .cast::<IMFSampleAllocatorControl>()
            .unwrap()
            .GetAllocatorUsage(0, &mut input, &mut usage)
            .unwrap();
        assert_eq!(
            (input, usage),
            (0, MFSampleAllocatorUsage_UsesCustomAllocator)
        );
        source
    }
}

fn negotiate(source: &IMFMediaSourceEx) -> IMFPresentationDescriptor {
    // SAFETY: the source and presentation descriptor stay alive for the calls.
    unsafe {
        let attrs = source.GetStreamAttributes(0).unwrap();
        assert_eq!(attrs.GetUINT32(&MF_DEVICESTREAM_STREAM_ID).unwrap(), 0);
        assert_eq!(
            attrs.GetGUID(&MF_DEVICESTREAM_STREAM_CATEGORY).unwrap(),
            PINNAME_VIDEO_CAPTURE
        );
        assert_eq!(
            source.GetStreamAttributes(1).unwrap_err().code(),
            MF_E_INVALIDSTREAMNUMBER
        );
        let pd = source.CreatePresentationDescriptor().unwrap();
        assert_eq!(pd.GetStreamDescriptorCount().unwrap(), 1);
        let mut selected = BOOL::default();
        let mut descriptor = None;
        pd.GetStreamDescriptorByIndex(0, &mut selected, &mut descriptor)
            .unwrap();
        assert!(selected.as_bool());
        let handler = descriptor.unwrap().GetMediaTypeHandler().unwrap();
        assert_eq!(handler.GetMediaTypeCount().unwrap(), 1);
        let ty = handler.GetCurrentMediaType().unwrap();
        assert_eq!(ty.GetGUID(&MF_MT_SUBTYPE).unwrap(), MFVideoFormat_NV12);
        assert_eq!(ty.GetUINT64(&MF_MT_FRAME_SIZE).unwrap(), (1280 << 32) | 720);
        assert_eq!(ty.GetUINT64(&MF_MT_FRAME_RATE).unwrap(), (30 << 32) | 1);
        assert_eq!(
            ty.GetUINT32(&MF_MT_SAMPLE_SIZE).unwrap() as usize,
            Y * 3 / 2
        );

        let start = PROPVARIANT::default();
        // Construct a valid MF presentation at a rate we did not advertise.
        let other = MFCreateMediaType().unwrap();
        ty.CopyAllItems(&other).unwrap();
        other.SetUINT64(&MF_MT_FRAME_RATE, (60 << 32) | 1).unwrap();
        let sd = MFCreateStreamDescriptor(0, &[Some(other.clone())]).unwrap();
        sd.GetMediaTypeHandler()
            .unwrap()
            .SetCurrentMediaType(&other)
            .unwrap();
        let bad = MFCreatePresentationDescriptor(Some(&[Some(sd)])).unwrap();
        bad.SelectStream(0).unwrap();
        assert_eq!(
            source.Start(&bad, ptr::null(), &start).unwrap_err().code(),
            MF_E_INVALIDMEDIATYPE
        );
        assert_eq!(
            source
                .Start(&pd, ptr::null(), &PROPVARIANT::from(1_i64))
                .unwrap_err()
                .code(),
            MF_E_INVALID_POSITION
        );
        pd.DeselectStream(0).unwrap();
        assert_eq!(
            source.Start(&pd, ptr::null(), &start).unwrap_err().code(),
            E_INVALIDARG
        );
        pd.SelectStream(0).unwrap();
        assert_eq!(
            source.Start(&pd, &CLASS, &start).unwrap_err().code(),
            MF_E_UNSUPPORTED_TIME_FORMAT
        );
        assert_eq!(
            source.Pause().unwrap_err().code(),
            MF_E_INVALID_STATE_TRANSITION
        );
        pd
    }
}

fn exercise(get_class: GetClass, unload: CanUnload, listener: &LocalListener) {
    let source = activate(get_class, unload);
    let pd = negotiate(&source);
    let start = PROPVARIANT::default();
    // SAFETY: the test owns this COM apartment. All references and event
    // queues are kept alive through shutdown and released before MFShutdown.
    unsafe {
        assert_eq!(
            listener
                .accept_timeout(Duration::from_millis(30))
                .err()
                .unwrap()
                .kind(),
            std::io::ErrorKind::TimedOut
        );

        let before = MFGetSystemTime();
        source.Start(&pd, ptr::null(), &start).unwrap();
        let stream: IMFMediaStream2 = object(&source, MENewStream);
        event(&source, MESourceStarted);
        event(&stream, MEStreamStarted);
        assert_eq!(stream.GetStreamState().unwrap(), MF_STREAM_STATE_RUNNING);
        assert_eq!(
            stream.GetMediaSource().unwrap(),
            source.cast::<IMFMediaSource>().unwrap()
        );
        assert_eq!(
            stream.GetEvent(MF_EVENT_FLAG_NO_WAIT).unwrap_err().code(),
            MF_E_NO_EVENTS_AVAILABLE
        );
        let mut pipe = listener.accept_timeout(LIMIT).unwrap();
        let token: IUnknown = pd.cast().unwrap();
        let mut last = before - 1;
        stream.RequestSample(&token).unwrap();
        let (first, off) = sample(&stream, &mut last);
        assert!(last <= MFGetSystemTime());
        assert_eq!(
            first.GetUINT32(&MFSampleExtension_Discontinuity).unwrap(),
            1
        );
        assert_eq!(
            first
                .GetUnknown::<IUnknown>(&MFSampleExtension_Token)
                .unwrap(),
            token
        );
        assert_eq!((off[0], off[260 * 1280 + 420], off[Y]), (16, 170, 128));

        let mut picture = vec![110; Y * 3 / 2];
        picture[..Y].fill(54);
        send(&mut pipe, 41, true, &picture); // late join during hold
        expect_picture(&stream, &mut last, &picture);
        send(&mut pipe, 42, true, &picture);
        let second: IUnknown = first.cast().unwrap();
        stream.RequestSample(&token).unwrap();
        stream.RequestSample(&second).unwrap();
        for expected in [&token, &second] {
            let previous = last;
            let (held, pixels) = sample(&stream, &mut last);
            assert!(last - previous >= 333_333);
            assert!(pixels == picture);
            assert_eq!(
                &held
                    .GetUnknown::<IUnknown>(&MFSampleExtension_Token)
                    .unwrap(),
                expected
            );
        }
        picture[..Y].fill(191);
        send(&mut pipe, 43, false, &picture);
        expect_picture(&stream, &mut last, &picture);
        drop(pipe);
        expect_picture(&stream, &mut last, &off);
        let mut pipe = listener.accept_timeout(LIMIT).unwrap();
        send(&mut pipe, 1, false, &picture); // fresh sequence space
        expect_picture(&stream, &mut last, &picture);

        stream.SetStreamState(MF_STREAM_STATE_STOPPED).unwrap();
        assert_eq!(
            stream.RequestSample(None).unwrap_err().code(),
            MF_E_INVALIDREQUEST
        );
        stream.SetStreamState(MF_STREAM_STATE_RUNNING).unwrap();
        for _ in 0..4 {
            stream.RequestSample(&token).unwrap();
        }
        source.Stop().unwrap();
        // Requests already delivered before Stop may precede the stopped
        // event. None may leak into the restarted stream.
        for delivered in 0..=4 {
            let kind = next_event(&stream).GetType().unwrap();
            if kind == MEStreamStopped.0 as u32 {
                break;
            }
            assert_eq!(kind, MEMediaSample.0 as u32);
            assert!(delivered < 4);
        }
        event(&source, MESourceStopped);
        drop(pipe);
        assert_eq!(stream.GetStreamState().unwrap(), MF_STREAM_STATE_STOPPED);
        source.Start(&pd, ptr::null(), &start).unwrap();
        let updated: IMFMediaStream2 = object(&source, MEUpdatedStream);
        assert_eq!(stream, updated);
        event(&source, MESourceStarted);
        event(&stream, MEStreamStarted);
        let _idle = listener.accept_timeout(LIMIT).unwrap();
        stream.RequestSample(None).unwrap();
        let (fresh, pixels) = sample(&stream, &mut last);
        assert!(pixels == off);
        assert_eq!(
            fresh
                .GetUnknown::<IUnknown>(&MFSampleExtension_Token)
                .unwrap_err()
                .code(),
            MF_E_ATTRIBUTENOTFOUND
        );
        assert_eq!(
            fresh.GetUINT32(&MFSampleExtension_Discontinuity).unwrap(),
            1
        );
        // Shut down a running source with an idle pipe and several outstanding requests.
        for _ in 0..4 {
            stream.RequestSample(&token).unwrap();
        }
        source.Shutdown().unwrap();
        assert_eq!(source.Stop().unwrap_err().code(), MF_E_SHUTDOWN);
        assert_eq!(
            stream.RequestSample(None).unwrap_err().code(),
            MF_E_SHUTDOWN
        );
        assert_eq!(
            stream.GetEvent(MF_EVENT_FLAG_NO_WAIT).unwrap_err().code(),
            MF_E_SHUTDOWN
        );
        assert_eq!(source.Shutdown().unwrap_err().code(), MF_E_SHUTDOWN);
        drop(source);
        assert_eq!(unload(), S_FALSE.0); // the stream still pins the DLL
    }
}

#[test]
fn unregistered_source_lifecycle_and_session_pipe_samples() {
    let socket = std::env::temp_dir().join(format!("isocast-mf-{}.sock", std::process::id()));
    // SAFETY: Windows supports process environment mutation across threads.
    // This is the sole test in the binary and never targets the real engine.
    unsafe { std::env::set_var("ISOCAST_SOCKET", &socket) };
    let (factory, unload, module) = exports();
    // SAFETY: this thread owns COM/MF initialization. All interfaces in
    // exercise drop before MFShutdown; flush callbacks before unloading.
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap();
        MFStartup(MF_VERSION, MFSTARTUP_FULL).unwrap();
        let mut session = 0;
        ProcessIdToSessionId(std::process::id(), &mut session).unwrap();
        let listener = LocalListener::bind(destination(&socket, session)).unwrap();
        exercise(factory, unload, &listener);
        // A callback already dispatched when Shutdown won the lock still
        // owns an async result. Let it return before tearing down MF.
        let until = Instant::now() + LIMIT;
        while unload() == S_FALSE.0 && Instant::now() < until {
            std::thread::park_timeout(Duration::from_millis(2));
        }
        assert_eq!(unload(), S_OK.0);
        MFShutdown().unwrap();
        CoUninitialize();
        assert_eq!(unload(), S_OK.0);
        if let Some(module) = module {
            FreeLibrary(module).unwrap();
        }
    }
}
