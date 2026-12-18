//! Hand-written COM object for the effect, following the COM aggregation rules
//! the Windows audio engine relies on: it creates every effect inside its own
//! wrapper ("outer" object). Then:
//! - the engine first gets the effect's *inner* IUnknown, which alone counts
//!   references to the effect;
//! - every other interface forwards QueryInterface, AddRef and Release to the
//!   wrapper, so the wrapper's count covers them;
//! - the effect never holds a counted reference to the wrapper.
//!
//! Without a wrapper the effect is its own controlling IUnknown.

use std::ffi::c_void;
use std::mem::offset_of;
use std::sync::atomic::{AtomicU32, Ordering};

use windows::core::{Interface, GUID, HRESULT};
use windows::Win32::Foundation::{E_NOINTERFACE, E_POINTER, HANDLE, S_OK};
use windows::Win32::Media::Audio::Apo::*;

use crate::MicEffect;

type QueryFn = unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT;
type CountFn = unsafe extern "system" fn(*mut c_void) -> u32;

#[repr(C)]
struct UnknownVtbl {
    query: QueryFn,
    add_ref: CountFn,
    release: CountFn,
}

#[repr(C)]
struct ApoVtbl {
    base: UnknownVtbl,
    reset: unsafe extern "system" fn(*mut c_void) -> HRESULT,
    get_latency: unsafe extern "system" fn(*mut c_void, *mut i64) -> HRESULT,
    get_registration: unsafe extern "system" fn(*mut c_void, *mut *mut APO_REG_PROPERTIES) -> HRESULT,
    initialize: unsafe extern "system" fn(*mut c_void, u32, *const u8) -> HRESULT,
    input_supported: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void, *mut *mut c_void) -> HRESULT,
    output_supported: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void, *mut *mut c_void) -> HRESULT,
    input_channels: unsafe extern "system" fn(*mut c_void, *mut u32) -> HRESULT,
}

#[repr(C)]
struct RtVtbl {
    base: UnknownVtbl,
    process: unsafe extern "system" fn(
        *mut c_void,
        u32,
        *const *const APO_CONNECTION_PROPERTY,
        u32,
        *mut *mut APO_CONNECTION_PROPERTY,
    ),
    calc_input: unsafe extern "system" fn(*mut c_void, u32) -> u32,
    calc_output: unsafe extern "system" fn(*mut c_void, u32) -> u32,
}

#[repr(C)]
struct ConfigVtbl {
    base: UnknownVtbl,
    lock: unsafe extern "system" fn(
        *mut c_void,
        u32,
        *const *const APO_CONNECTION_DESCRIPTOR,
        u32,
        *const *const APO_CONNECTION_DESCRIPTOR,
    ) -> HRESULT,
    unlock: unsafe extern "system" fn(*mut c_void) -> HRESULT,
}

#[repr(C)]
struct EffectsVtbl {
    base: UnknownVtbl,
    get_effects: unsafe extern "system" fn(*mut c_void, *mut *mut GUID, *mut u32, HANDLE) -> HRESULT,
}

/// One effect instance. Each `*_vtbl` field is the address handed out for
/// that interface.
#[repr(C)]
struct Object {
    apo_vtbl: *const ApoVtbl,
    rt_vtbl: *const RtVtbl,
    config_vtbl: *const ConfigVtbl,
    effects_vtbl: *const EffectsVtbl,
    inner_vtbl: *const UnknownVtbl,
    refs: AtomicU32,
    /// The controlling IUnknown: the wrapper, or `inner_vtbl` itself. Not counted.
    controller: *mut c_void,
    effect: MicEffect,
}

/// Turns an interface pointer back into its object.
macro_rules! object {
    ($this:expr, $field:ident) => {
        &*(($this as *mut u8).sub(offset_of!(Object, $field)) as *const Object)
    };
}

unsafe fn controller_query(object: &Object, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    let vtbl = *(object.controller as *const *const UnknownVtbl);
    ((*vtbl).query)(object.controller, iid, out)
}

unsafe fn controller_add_ref(object: &Object) -> u32 {
    let vtbl = *(object.controller as *const *const UnknownVtbl);
    ((*vtbl).add_ref)(object.controller)
}

unsafe fn controller_release(object: &Object) -> u32 {
    let vtbl = *(object.controller as *const *const UnknownVtbl);
    ((*vtbl).release)(object.controller)
}

/// The three forwarding IUnknown methods for one interface field.
macro_rules! forwarding_unknown {
    ($field:ident, $query:ident, $add:ident, $release:ident) => {
        unsafe extern "system" fn $query(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
            controller_query(object!(this, $field), iid, out)
        }
        unsafe extern "system" fn $add(this: *mut c_void) -> u32 {
            controller_add_ref(object!(this, $field))
        }
        unsafe extern "system" fn $release(this: *mut c_void) -> u32 {
            controller_release(object!(this, $field))
        }
    };
}

forwarding_unknown!(apo_vtbl, apo_query, apo_add_ref, apo_release);
forwarding_unknown!(rt_vtbl, rt_query, rt_add_ref, rt_release);
forwarding_unknown!(config_vtbl, config_query, config_add_ref, config_release);
forwarding_unknown!(effects_vtbl, effects_query, effects_add_ref, effects_release);

fn hresult(result: windows::core::Result<()>) -> HRESULT {
    match result {
        Ok(()) => S_OK,
        Err(e) => e.code(),
    }
}

// ----- IAudioProcessingObject ------------------------------------------------------

unsafe extern "system" fn reset(this: *mut c_void) -> HRESULT {
    hresult(IAudioProcessingObject_Impl::Reset(&object!(this, apo_vtbl).effect))
}

unsafe extern "system" fn get_latency(this: *mut c_void, out: *mut i64) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    match IAudioProcessingObject_Impl::GetLatency(&object!(this, apo_vtbl).effect) {
        Ok(v) => {
            *out = v;
            S_OK
        }
        Err(e) => e.code(),
    }
}

unsafe extern "system" fn get_registration(this: *mut c_void, out: *mut *mut APO_REG_PROPERTIES) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    match IAudioProcessingObject_Impl::GetRegistrationProperties(&object!(this, apo_vtbl).effect) {
        Ok(v) => {
            *out = v;
            S_OK
        }
        Err(e) => e.code(),
    }
}

unsafe extern "system" fn initialize(this: *mut c_void, size: u32, data: *const u8) -> HRESULT {
    hresult(IAudioProcessingObject_Impl::Initialize(&object!(this, apo_vtbl).effect, size, data))
}

unsafe fn format_answer(
    result: windows::core::Result<IAudioMediaType>,
    out: *mut *mut c_void,
) -> HRESULT {
    match result {
        Ok(media) => {
            *out = media.into_raw();
            S_OK
        }
        Err(e) => {
            *out = std::ptr::null_mut();
            e.code()
        }
    }
}

unsafe extern "system" fn input_supported(
    this: *mut c_void,
    opposite: *mut c_void,
    requested: *mut c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    let result = IAudioProcessingObject_Impl::IsInputFormatSupported(
        &object!(this, apo_vtbl).effect,
        IAudioMediaType::from_raw_borrowed(&opposite),
        IAudioMediaType::from_raw_borrowed(&requested),
    );
    format_answer(result, out)
}

unsafe extern "system" fn output_supported(
    this: *mut c_void,
    opposite: *mut c_void,
    requested: *mut c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    let result = IAudioProcessingObject_Impl::IsOutputFormatSupported(
        &object!(this, apo_vtbl).effect,
        IAudioMediaType::from_raw_borrowed(&opposite),
        IAudioMediaType::from_raw_borrowed(&requested),
    );
    format_answer(result, out)
}

unsafe extern "system" fn input_channels(this: *mut c_void, out: *mut u32) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    match IAudioProcessingObject_Impl::GetInputChannelCount(&object!(this, apo_vtbl).effect) {
        Ok(v) => {
            *out = v;
            S_OK
        }
        Err(e) => e.code(),
    }
}

// ----- IAudioProcessingObjectRT ------------------------------------------------------

unsafe extern "system" fn process(
    this: *mut c_void,
    inputs: u32,
    input: *const *const APO_CONNECTION_PROPERTY,
    outputs: u32,
    output: *mut *mut APO_CONNECTION_PROPERTY,
) {
    IAudioProcessingObjectRT_Impl::APOProcess(&object!(this, rt_vtbl).effect, inputs, input, outputs, output)
}

unsafe extern "system" fn calc_input(this: *mut c_void, frames: u32) -> u32 {
    IAudioProcessingObjectRT_Impl::CalcInputFrames(&object!(this, rt_vtbl).effect, frames)
}

unsafe extern "system" fn calc_output(this: *mut c_void, frames: u32) -> u32 {
    IAudioProcessingObjectRT_Impl::CalcOutputFrames(&object!(this, rt_vtbl).effect, frames)
}

// ----- IAudioProcessingObjectConfiguration ---------------------------------------------

unsafe extern "system" fn lock(
    this: *mut c_void,
    inputs: u32,
    input: *const *const APO_CONNECTION_DESCRIPTOR,
    outputs: u32,
    output: *const *const APO_CONNECTION_DESCRIPTOR,
) -> HRESULT {
    hresult(IAudioProcessingObjectConfiguration_Impl::LockForProcess(
        &object!(this, config_vtbl).effect,
        inputs,
        input,
        outputs,
        output,
    ))
}

unsafe extern "system" fn unlock(this: *mut c_void) -> HRESULT {
    hresult(IAudioProcessingObjectConfiguration_Impl::UnlockForProcess(&object!(this, config_vtbl).effect))
}

// ----- IAudioSystemEffects2 ------------------------------------------------------------

unsafe extern "system" fn get_effects(this: *mut c_void, ids: *mut *mut GUID, count: *mut u32, event: HANDLE) -> HRESULT {
    hresult(IAudioSystemEffects2_Impl::GetEffectsList(&object!(this, effects_vtbl).effect, ids, count, event))
}

// ----- The inner (non-forwarding) IUnknown ------------------------------------------

unsafe extern "system" fn inner_query(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    if iid.is_null() || out.is_null() {
        return E_POINTER;
    }
    let object = object!(this, inner_vtbl) as *const Object as *mut Object;
    let iid = *iid;
    let found: *mut c_void = if iid == windows::core::IUnknown::IID {
        std::ptr::addr_of_mut!((*object).inner_vtbl).cast()
    } else if iid == IAudioProcessingObject::IID {
        std::ptr::addr_of_mut!((*object).apo_vtbl).cast()
    } else if iid == IAudioProcessingObjectRT::IID {
        std::ptr::addr_of_mut!((*object).rt_vtbl).cast()
    } else if iid == IAudioProcessingObjectConfiguration::IID {
        std::ptr::addr_of_mut!((*object).config_vtbl).cast()
    } else if iid == IAudioSystemEffects::IID || iid == IAudioSystemEffects2::IID {
        std::ptr::addr_of_mut!((*object).effects_vtbl).cast()
    } else {
        crate::log(&format!("asked for unsupported interface {iid:?}"));
        *out = std::ptr::null_mut();
        return E_NOINTERFACE;
    };
    // Count the reference through the interface handed out: the inner IUnknown
    // counts itself, the others count on the controller.
    let vtbl = *(found as *const *const UnknownVtbl);
    ((*vtbl).add_ref)(found);
    *out = found;
    S_OK
}

unsafe extern "system" fn inner_add_ref(this: *mut c_void) -> u32 {
    object!(this, inner_vtbl).refs.fetch_add(1, Ordering::AcqRel) + 1
}

unsafe extern "system" fn inner_release(this: *mut c_void) -> u32 {
    let object = object!(this, inner_vtbl);
    let before = object.refs.fetch_sub(1, Ordering::AcqRel);
    if before == 1 {
        drop(Box::from_raw(object as *const Object as *mut Object));
        return 0;
    }
    before.wrapping_sub(1)
}

static APO_VTBL: ApoVtbl = ApoVtbl {
    base: UnknownVtbl { query: apo_query, add_ref: apo_add_ref, release: apo_release },
    reset,
    get_latency,
    get_registration,
    initialize,
    input_supported,
    output_supported,
    input_channels,
};
static RT_VTBL: RtVtbl = RtVtbl {
    base: UnknownVtbl { query: rt_query, add_ref: rt_add_ref, release: rt_release },
    process,
    calc_input,
    calc_output,
};
static CONFIG_VTBL: ConfigVtbl = ConfigVtbl {
    base: UnknownVtbl { query: config_query, add_ref: config_add_ref, release: config_release },
    lock,
    unlock,
};
static EFFECTS_VTBL: EffectsVtbl = EffectsVtbl {
    base: UnknownVtbl { query: effects_query, add_ref: effects_add_ref, release: effects_release },
    get_effects,
};
static INNER_VTBL: UnknownVtbl = UnknownVtbl { query: inner_query, add_ref: inner_add_ref, release: inner_release };

/// Creates an effect. With a wrapper (`outer`), only IUnknown may be asked for
/// and the inner IUnknown is returned.
pub unsafe fn create(outer: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    *out = std::ptr::null_mut();
    if !outer.is_null() && *iid != windows::core::IUnknown::IID {
        return windows::Win32::Foundation::CLASS_E_NOAGGREGATION;
    }
    let object = Box::into_raw(Box::new(Object {
        apo_vtbl: &APO_VTBL,
        rt_vtbl: &RT_VTBL,
        config_vtbl: &CONFIG_VTBL,
        effects_vtbl: &EFFECTS_VTBL,
        inner_vtbl: &INNER_VTBL,
        refs: AtomicU32::new(1),
        controller: std::ptr::null_mut(),
        effect: MicEffect::new(),
    }));
    let inner: *mut c_void = std::ptr::addr_of_mut!((*object).inner_vtbl).cast();
    (*object).controller = if outer.is_null() { inner } else { outer };
    if !outer.is_null() {
        *out = inner; // keeps the one reference made above
        return S_OK;
    }
    let result = inner_query(inner, iid, out);
    inner_release(inner); // the reference made above; `out` holds its own now
    result
}
