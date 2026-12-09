//! Minimal, dynamic OpenVR C-API bindings (`openvr_api.dll`) for SteamVR overlay rendering.
//!
//! Uses `libloading` at runtime so no C++ compiler or CMake is required to build WristRig.
//! Function table layouts match Valve's `openvr_capi.h` (`IVRSystem_026` and `IVROverlay_029`).

#![allow(dead_code, non_camel_case_types, non_snake_case)]

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use libloading::Library;
use tracing::{info, warn};

pub const VR_APPLICATION_OVERLAY: i32 = 2;
pub const TRACKING_UNIVERSE_STANDING: i32 = 1;
pub const TRACKED_CONTROLLER_ROLE_LEFT_HAND: i32 = 1;
pub const TRACKED_CONTROLLER_ROLE_RIGHT_HAND: i32 = 2;
pub const PROP_DEVICE_IS_CHARGING_BOOL: i32 = 1011;
pub const PROP_DEVICE_BATTERY_PERCENTAGE_FLOAT: i32 = 1012;

pub const VR_EVENT_MOUSE_MOVE: u32 = 300;
pub const VR_EVENT_MOUSE_BUTTON_DOWN: u32 = 301;
pub const VR_EVENT_MOUSE_BUTTON_UP: u32 = 302;
pub const VR_EVENT_QUIT: u32 = 700;

pub const VR_OVERLAY_INPUT_METHOD_NONE: i32 = 0;
pub const VR_OVERLAY_INPUT_METHOD_MOUSE: i32 = 1;
pub const VR_OVERLAY_FLAG_MAKE_INTERACTIVE_IF_VISIBLE: i32 = 65536;
pub const VR_OVERLAY_FLAG_IS_PREMULTIPLIED: i32 = 2_097_152;
pub const TEXTURE_TYPE_DIRECTX: i32 = 0;
pub const COLOR_SPACE_AUTO: i32 = 0;
pub const K_N_ACTION_SET_OVERLAY_GLOBAL_PRIORITY_MIN: i32 = 16_777_216;

pub const K_UN_TRACKED_DEVICE_INDEX_HMD: u32 = 0;
pub const K_UN_MAX_TRACKED_DEVICE_COUNT: usize = 64;
pub const K_UN_TRACKED_DEVICE_INDEX_INVALID: u32 = u32::MAX;

pub type TrackedDeviceIndex_t = u32;
pub type VROverlayHandle_t = u64;
pub type EVRInitError = i32;
pub type EVROverlayError = i32;
pub type ETrackedPropertyError = i32;
pub type EVRInputError = i32;
pub type VRActionSetHandle_t = u64;
pub type VRActionHandle_t = u64;
pub type VRInputValueHandle_t = u64;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct VRTextureBounds_t {
    pub uMin: f32,
    pub vMin: f32,
    pub uMax: f32,
    pub vMax: f32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct VRActiveActionSet_t {
    pub ulActionSet: VRActionSetHandle_t,
    pub ulRestrictedToDevice: VRInputValueHandle_t,
    pub ulSecondaryActionSet: VRActionSetHandle_t,
    pub unPadding: u32,
    pub nPriority: i32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct InputAnalogActionData_t {
    pub bActive: bool,
    pub activeOrigin: VRInputValueHandle_t,
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub deltaX: f32,
    pub deltaY: f32,
    pub deltaZ: f32,
    pub fUpdateTime: f32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct InputDigitalActionData_t {
    pub bActive: bool,
    pub activeOrigin: VRInputValueHandle_t,
    pub bState: bool,
    pub bChanged: bool,
    pub fUpdateTime: f32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Texture_t {
    pub handle: *mut c_void,
    pub eType: i32,
    pub eColorSpace: i32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct HmdMatrix34_t {
    pub m: [[f32; 4]; 3],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct HmdVector2_t {
    pub v: [f32; 2],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct HmdVector3_t {
    pub v: [f32; 3],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct TrackedDevicePose_t {
    pub mDeviceToAbsoluteTracking: HmdMatrix34_t,
    pub vVelocity: HmdVector3_t,
    pub vAngularVelocity: HmdVector3_t,
    pub eTrackingResult: i32,
    pub bPoseIsValid: bool,
    pub bDeviceIsConnected: bool,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct VREvent_Mouse_t {
    pub x: f32,
    pub y: f32,
    pub button: u32,
    pub cursorIndex: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union VREvent_Data_t {
    pub mouse: VREvent_Mouse_t,
    pub raw: [u64; 8],
}

impl Default for VREvent_Data_t {
    fn default() -> Self {
        Self { raw: [0; 8] }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct VREvent_t {
    pub eventType: u32,
    pub trackedDeviceIndex: TrackedDeviceIndex_t,
    pub eventAgeSeconds: f32,
    pub data: VREvent_Data_t,
}

/// Exact C function table layout for `FnTable:IVRSystem_026`.
#[repr(C)]
pub struct VR_IVRSystem_FnTable {
    pub GetRecommendedRenderTargetSize: *const c_void,
    pub GetProjectionMatrix: *const c_void,
    pub GetProjectionRaw: *const c_void,
    pub ComputeDistortion: *const c_void,
    pub ComputeDistortionSet: *const c_void,
    pub GetEyeToHeadTransform: *const c_void,
    pub GetTimeSinceLastVsync: *const c_void,
    pub GetD3D9AdapterIndex: *const c_void,
    pub GetDXGIOutputInfo: *const c_void,
    pub GetOutputDevice: *const c_void,
    pub IsDisplayOnDesktop: *const c_void,
    pub SetDisplayVisibility: *const c_void,
    pub GetDeviceToAbsoluteTrackingPose: unsafe extern "system" fn(
        eOrigin: i32,
        fPredictedSecondsToPhotonsFromNow: f32,
        pTrackedDevicePoseArray: *mut TrackedDevicePose_t,
        unTrackedDevicePoseArrayCount: u32,
    ),
    pub GetSeatedZeroPoseToStandingAbsoluteTrackingPose: *const c_void,
    pub GetRawZeroPoseToStandingAbsoluteTrackingPose: *const c_void,
    pub GetSortedTrackedDeviceIndicesOfClass: *const c_void,
    pub GetTrackedDeviceActivityLevel: *const c_void,
    pub ApplyTransform: *const c_void,
    pub GetTrackedDeviceIndexForControllerRole:
        unsafe extern "system" fn(unDeviceType: i32) -> TrackedDeviceIndex_t,
    pub GetControllerRoleForTrackedDeviceIndex: *const c_void,
    pub GetTrackedDeviceClass: *const c_void,
    pub IsTrackedDeviceConnected:
        unsafe extern "system" fn(unDeviceIndex: TrackedDeviceIndex_t) -> bool,
    pub GetBoolTrackedDeviceProperty: unsafe extern "system" fn(
        unDeviceIndex: TrackedDeviceIndex_t,
        prop: i32,
        pError: *mut ETrackedPropertyError,
    ) -> bool,
    pub GetFloatTrackedDeviceProperty: unsafe extern "system" fn(
        unDeviceIndex: TrackedDeviceIndex_t,
        prop: i32,
        pError: *mut ETrackedPropertyError,
    ) -> f32,
    pub GetInt32TrackedDeviceProperty: *const c_void,
    pub GetUint64TrackedDeviceProperty: *const c_void,
    pub GetMatrix34TrackedDeviceProperty: *const c_void,
    pub GetArrayTrackedDeviceProperty: *const c_void,
    pub GetStringTrackedDeviceProperty: *const c_void,
    pub GetPropErrorNameFromEnum: *const c_void,
    pub PollNextEvent:
        unsafe extern "system" fn(pEvent: *mut VREvent_t, uncbVREvent: u32) -> bool,
    pub PollNextEventWithPose: *const c_void,
    pub PollNextEventWithPoseAndOverlays: *const c_void,
    pub GetEventTypeNameFromEnum: *const c_void,
    pub GetHiddenAreaMesh: *const c_void,
    pub GetEyeTrackedFoveationCenter: *const c_void,
    pub GetEyeTrackedFoveationCenterForProjection: *const c_void,
    pub GetControllerState: *const c_void,
    pub GetControllerStateWithPose: *const c_void,
    pub TriggerHapticPulse: unsafe extern "system" fn(
        unControllerDeviceIndex: TrackedDeviceIndex_t,
        unAxisId: u32,
        usDurationMicroSec: u16,
    ),
}

/// Exact C function table layout for `FnTable:IVROverlay_029` (up to `SetOverlayRaw`).
#[repr(C)]
pub struct VR_IVROverlay_FnTable {
    pub FindOverlay: *const c_void,
    pub CreateOverlay: unsafe extern "system" fn(
        pchOverlayKey: *const c_char,
        pchOverlayName: *const c_char,
        pOverlayHandle: *mut VROverlayHandle_t,
    ) -> EVROverlayError,
    pub CreateSubviewOverlay: *const c_void,
    pub DestroyOverlay:
        unsafe extern "system" fn(ulOverlayHandle: VROverlayHandle_t) -> EVROverlayError,
    pub GetOverlayKey: *const c_void,
    pub GetOverlayName: *const c_void,
    pub SetOverlayName: *const c_void,
    pub GetOverlayImageData: *const c_void,
    pub GetOverlayErrorNameFromEnum:
        unsafe extern "system" fn(error: EVROverlayError) -> *const c_char,
    pub SetOverlayRenderingPid: *const c_void,
    pub GetOverlayRenderingPid: *const c_void,
    pub SetOverlayFlag: unsafe extern "system" fn(
        ulOverlayHandle: VROverlayHandle_t,
        eOverlayFlag: i32,
        bEnabled: bool,
    ) -> EVROverlayError,
    pub GetOverlayFlag: *const c_void,
    pub GetOverlayFlags: *const c_void,
    pub SetOverlayColor: *const c_void,
    pub GetOverlayColor: *const c_void,
    pub SetOverlayAlpha: unsafe extern "system" fn(
        ulOverlayHandle: VROverlayHandle_t,
        fAlpha: f32,
    ) -> EVROverlayError,
    pub GetOverlayAlpha: *const c_void,
    pub SetOverlayTexelAspect: *const c_void,
    pub GetOverlayTexelAspect: *const c_void,
    pub SetOverlaySortOrder: unsafe extern "system" fn(
        ulOverlayHandle: VROverlayHandle_t,
        unSortOrder: u32,
    ) -> EVROverlayError,
    pub GetOverlaySortOrder: *const c_void,
    pub SetOverlayWidthInMeters: unsafe extern "system" fn(
        ulOverlayHandle: VROverlayHandle_t,
        fWidthInMeters: f32,
    ) -> EVROverlayError,
    pub GetOverlayWidthInMeters: *const c_void,
    pub SetOverlayCurvature: unsafe extern "system" fn(
        ulOverlayHandle: VROverlayHandle_t,
        fCurvature: f32,
    ) -> EVROverlayError,
    pub GetOverlayCurvature: *const c_void,
    pub SetOverlayPreCurvePitch: *const c_void,
    pub GetOverlayPreCurvePitch: *const c_void,
    pub SetOverlayTextureColorSpace: *const c_void,
    pub GetOverlayTextureColorSpace: *const c_void,
    pub SetOverlayTextureBounds: unsafe extern "system" fn(
        ulOverlayHandle: VROverlayHandle_t,
        pOverlayTextureBounds: *const VRTextureBounds_t,
    ) -> EVROverlayError,
    pub GetOverlayTextureBounds: *const c_void,
    pub GetOverlayTransformType: *const c_void,
    pub SetOverlayTransformAbsolute: unsafe extern "system" fn(
        ulOverlayHandle: VROverlayHandle_t,
        eTrackingOrigin: i32,
        pmatTrackingOriginToOverlayTransform: *const HmdMatrix34_t,
    ) -> EVROverlayError,
    pub GetOverlayTransformAbsolute: *const c_void,
    pub SetOverlayTransformTrackedDeviceRelative: unsafe extern "system" fn(
        ulOverlayHandle: VROverlayHandle_t,
        unTrackedDevice: TrackedDeviceIndex_t,
        pmatTrackedDeviceToOverlayTransform: *const HmdMatrix34_t,
    ) -> EVROverlayError,
    pub GetOverlayTransformTrackedDeviceRelative: *const c_void,
    pub SetOverlayTransformTrackedDeviceComponent: *const c_void,
    pub GetOverlayTransformTrackedDeviceComponent: *const c_void,
    pub SetOverlayTransformCursor: *const c_void,
    pub GetOverlayTransformCursor: *const c_void,
    pub SetOverlayTransformProjection: *const c_void,
    pub SetSubviewPosition: *const c_void,
    pub ShowOverlay:
        unsafe extern "system" fn(ulOverlayHandle: VROverlayHandle_t) -> EVROverlayError,
    pub HideOverlay:
        unsafe extern "system" fn(ulOverlayHandle: VROverlayHandle_t) -> EVROverlayError,
    pub IsOverlayVisible: unsafe extern "system" fn(ulOverlayHandle: VROverlayHandle_t) -> bool,
    pub GetTransformForOverlayCoordinates: *const c_void,
    pub WaitFrameSync: unsafe extern "system" fn(nTimeoutMs: u32) -> EVROverlayError,
    pub WaitLatchSync: *const c_void,
    pub PollNextOverlayEvent: unsafe extern "system" fn(
        ulOverlayHandle: VROverlayHandle_t,
        pEvent: *mut VREvent_t,
        uncbVREvent: u32,
    ) -> bool,
    pub GetOverlayInputMethod: *const c_void,
    pub SetOverlayInputMethod: unsafe extern "system" fn(
        ulOverlayHandle: VROverlayHandle_t,
        eInputMethod: i32,
    ) -> EVROverlayError,
    pub GetOverlayMouseScale: *const c_void,
    pub SetOverlayMouseScale: unsafe extern "system" fn(
        ulOverlayHandle: VROverlayHandle_t,
        pvecMouseScale: *const HmdVector2_t,
    ) -> EVROverlayError,
    pub ComputeOverlayIntersection: *const c_void,
    pub IsHoverTargetOverlay: *const c_void,
    pub SetOverlayIntersectionMask: *const c_void,
    pub TriggerLaserMouseHapticVibration: *const c_void,
    pub SetOverlayCursor: *const c_void,
    pub SetOverlayCursorPositionOverride: *const c_void,
    pub ClearOverlayCursorPositionOverride: *const c_void,
    pub SetOverlayTexture: unsafe extern "system" fn(
        ulOverlayHandle: VROverlayHandle_t,
        pTexture: *const Texture_t,
    ) -> EVROverlayError,
    pub ClearOverlayTexture:
        unsafe extern "system" fn(ulOverlayHandle: VROverlayHandle_t) -> EVROverlayError,
    pub SetOverlayRaw: unsafe extern "system" fn(
        ulOverlayHandle: VROverlayHandle_t,
        pvBuffer: *const c_void,
        unWidth: u32,
        unHeight: u32,
        unBytesPerPixel: u32,
    ) -> EVROverlayError,
}

/// Exact C function table layout for `FnTable:IVRInput_012` (first 7 entry points).
#[repr(C)]
pub struct VR_IVRInput_FnTable {
    pub SetActionManifestPath:
        unsafe extern "system" fn(pchActionManifestPath: *const c_char) -> EVRInputError,
    pub GetActionSetHandle: unsafe extern "system" fn(
        pchActionSetName: *const c_char,
        pHandle: *mut VRActionSetHandle_t,
    ) -> EVRInputError,
    pub GetActionHandle: unsafe extern "system" fn(
        pchActionName: *const c_char,
        pHandle: *mut VRActionHandle_t,
    ) -> EVRInputError,
    pub GetInputSourceHandle: unsafe extern "system" fn(
        pchInputSourcePath: *const c_char,
        pHandle: *mut VRInputValueHandle_t,
    ) -> EVRInputError,
    pub UpdateActionState: unsafe extern "system" fn(
        pSets: *mut VRActiveActionSet_t,
        unSizeOfVRSelectedActionSet_t: u32,
        unSetCount: u32,
    ) -> EVRInputError,
    pub GetDigitalActionData: unsafe extern "system" fn(
        action: VRActionHandle_t,
        pActionData: *mut InputDigitalActionData_t,
        unActionDataSize: u32,
        ulRestrictToDevice: VRInputValueHandle_t,
    ) -> EVRInputError,
    pub GetAnalogActionData: unsafe extern "system" fn(
        action: VRActionHandle_t,
        pActionData: *mut InputAnalogActionData_t,
        unActionDataSize: u32,
        ulRestrictToDevice: VRInputValueHandle_t,
    ) -> EVRInputError,
}

type FnVRInitInternal = unsafe extern "C" fn(*mut EVRInitError, c_int) -> usize;
type FnVRShutdownInternal = unsafe extern "C" fn();
type FnVRGetGenericInterface =
    unsafe extern "C" fn(*const c_char, *mut EVRInitError) -> *const c_void;
type FnVRGetInitErrorDesc = unsafe extern "C" fn(EVRInitError) -> *const c_char;

/// Live handle to `openvr_api.dll` and its `IVRSystem`, `IVROverlay`, and `IVRInput` tables.
pub type EVRSettingsError = i32;
pub type EVRApplicationError = i32;

#[repr(C)]
pub struct VR_IVRApplications_FnTable {
    pub AddApplicationManifest: unsafe extern "system" fn(
        pchApplicationManifestFullPath: *const c_char,
        bTemporary: bool,
    ) -> EVRApplicationError,
    pub RemoveApplicationManifest: unsafe extern "system" fn(
        pchApplicationManifestFullPath: *const c_char,
    ) -> EVRApplicationError,
    pub IsApplicationInstalled: unsafe extern "system" fn(pchAppKey: *const c_char) -> bool,
    pub GetApplicationCount: unsafe extern "system" fn() -> u32,
    pub GetApplicationKeyByIndex: *const c_void,
    pub GetApplicationKeyByProcessId: *const c_void,
    pub LaunchApplication: *const c_void,
    pub LaunchTemplateApplication: *const c_void,
    pub LaunchApplicationFromMimeType: *const c_void,
    pub LaunchDashboardOverlay: *const c_void,
    pub CancelApplicationLaunch: *const c_void,
    pub IdentifyApplication: *const c_void,
    pub GetApplicationProcessId: *const c_void,
    pub GetApplicationsErrorNameFromEnum:
        unsafe extern "system" fn(error: EVRApplicationError) -> *const c_char,
    pub GetApplicationPropertyString: *const c_void,
    pub GetApplicationPropertyBool: *const c_void,
    pub GetApplicationPropertyUint64: *const c_void,
    pub SetApplicationAutoLaunch: unsafe extern "system" fn(
        pchAppKey: *const c_char,
        bAutoLaunch: bool,
    ) -> EVRApplicationError,
    pub GetApplicationAutoLaunch: unsafe extern "system" fn(pchAppKey: *const c_char) -> bool,
}

#[repr(C)]
pub struct VR_IVRSettings_FnTable {
    pub GetSettingsErrorNameFromEnum:
        unsafe extern "system" fn(eError: EVRSettingsError) -> *const c_char,
    pub SetBool: unsafe extern "system" fn(
        pchSection: *const c_char,
        pchSettingsKey: *const c_char,
        bValue: bool,
        peError: *mut EVRSettingsError,
    ),
    pub SetInt32: unsafe extern "system" fn(
        pchSection: *const c_char,
        pchSettingsKey: *const c_char,
        nValue: i32,
        peError: *mut EVRSettingsError,
    ),
    pub SetFloat: unsafe extern "system" fn(
        pchSection: *const c_char,
        pchSettingsKey: *const c_char,
        flValue: f32,
        peError: *mut EVRSettingsError,
    ),
    pub SetString: unsafe extern "system" fn(
        pchSection: *const c_char,
        pchSettingsKey: *const c_char,
        pchValue: *const c_char,
        peError: *mut EVRSettingsError,
    ),
    pub GetBool: unsafe extern "system" fn(
        pchSection: *const c_char,
        pchSettingsKey: *const c_char,
        peError: *mut EVRSettingsError,
    ) -> bool,
    pub GetInt32: unsafe extern "system" fn(
        pchSection: *const c_char,
        pchSettingsKey: *const c_char,
        peError: *mut EVRSettingsError,
    ) -> i32,
    pub GetFloat: unsafe extern "system" fn(
        pchSection: *const c_char,
        pchSettingsKey: *const c_char,
        peError: *mut EVRSettingsError,
    ) -> f32,
    pub GetString: unsafe extern "system" fn(
        pchSection: *const c_char,
        pchSettingsKey: *const c_char,
        pchValue: *mut c_char,
        unValueLen: u32,
        peError: *mut EVRSettingsError,
    ),
    pub RemoveSection:
        unsafe extern "system" fn(pchSection: *const c_char, peError: *mut EVRSettingsError),
    pub RemoveKeyInSection: unsafe extern "system" fn(
        pchSection: *const c_char,
        pchSettingsKey: *const c_char,
        peError: *mut EVRSettingsError,
    ),
}

pub struct OpenVrClient {
    _lib: Library,
    shutdown_fn: FnVRShutdownInternal,
    pub system: *const VR_IVRSystem_FnTable,
    pub overlay: *const VR_IVROverlay_FnTable,
    pub input: Option<*const VR_IVRInput_FnTable>,
    pub applications: Option<*const VR_IVRApplications_FnTable>,
}

// OpenVR pointers are owned exclusively by the dedicated VR thread once moved there.
unsafe impl Send for OpenVrClient {}

impl OpenVrClient {
    /// Locate `openvr_api.dll`, initialize SteamVR in Overlay mode, and resolve function tables.
    pub fn init_overlay() -> Result<Self> {
        let dll_path = locate_openvr_dll()?;
        let lib = unsafe { Library::new(&dll_path) }
            .with_context(|| format!("failed to load {}", dll_path.display()))?;

        unsafe {
            let init_fn: libloading::Symbol<FnVRInitInternal> = lib
                .get(b"VR_InitInternal\0")
                .context("missing VR_InitInternal in openvr_api.dll")?;
            let shutdown_fn: FnVRShutdownInternal = *lib
                .get::<FnVRShutdownInternal>(b"VR_ShutdownInternal\0")
                .context("missing VR_ShutdownInternal in openvr_api.dll")?;
            let get_iface: libloading::Symbol<FnVRGetGenericInterface> = lib
                .get(b"VR_GetGenericInterface\0")
                .context("missing VR_GetGenericInterface in openvr_api.dll")?;
            let err_desc_fn: Option<libloading::Symbol<FnVRGetInitErrorDesc>> =
                lib.get(b"VR_GetVRInitErrorAsEnglishDescription\0").ok();

            let mut init_err: EVRInitError = 0;
            init_fn(&mut init_err, VR_APPLICATION_OVERLAY);
            if init_err != 0 {
                let desc = describe_init_error(err_desc_fn.as_deref(), init_err);
                bail!("OpenVR VR_InitInternal failed (code {init_err}): {desc}");
            }

            let system = resolve_fn_table::<VR_IVRSystem_FnTable>(
                &get_iface,
                err_desc_fn.as_deref(),
                &[
                    "FnTable:IVRSystem_026",
                    "FnTable:IVRSystem_025",
                    "FnTable:IVRSystem_024",
                    "FnTable:IVRSystem_023",
                    "FnTable:IVRSystem_022",
                ],
            );

            let system = match system {
                Ok(ptr) => ptr,
                Err(err) => {
                    shutdown_fn();
                    return Err(err);
                }
            };

            let overlay = resolve_fn_table::<VR_IVROverlay_FnTable>(
                &get_iface,
                err_desc_fn.as_deref(),
                &[
                    "FnTable:IVROverlay_029",
                    "FnTable:IVROverlay_028",
                    "FnTable:IVROverlay_027",
                    "FnTable:IVROverlay_026",
                    "FnTable:IVROverlay_025",
                ],
            );

            let overlay = match overlay {
                Ok(ptr) => ptr,
                Err(err) => {
                    shutdown_fn();
                    return Err(err);
                }
            };

            let input = resolve_fn_table::<VR_IVRInput_FnTable>(
                &get_iface,
                err_desc_fn.as_deref(),
                &[
                    "FnTable:IVRInput_012",
                    "FnTable:IVRInput_011",
                    "FnTable:IVRInput_010",
                ],
            )
            .ok();

            let applications = resolve_fn_table::<VR_IVRApplications_FnTable>(
                &get_iface,
                err_desc_fn.as_deref(),
                &["FnTable:IVRApplications_007", "FnTable:IVRApplications_006"],
            )
            .ok();

            if let Ok(settings) = resolve_fn_table::<VR_IVRSettings_FnTable>(
                &get_iface,
                err_desc_fn.as_deref(),
                &["FnTable:IVRSettings_003"],
            ) {
                ensure_global_action_set_priority(settings);
            }

            Ok(Self {
                _lib: lib,
                shutdown_fn,
                system,
                overlay,
                input,
                applications,
            })
        }
    }

    pub fn overlay_error_name(&self, err: EVROverlayError) -> String {
        unsafe {
            let ptr = ((*self.overlay).GetOverlayErrorNameFromEnum)(err);
            if ptr.is_null() {
                format!("EVROverlayError({err})")
            } else {
                CStr::from_ptr(ptr).to_string_lossy().into_owned()
            }
        }
    }

    /// Return true if WristRig is currently registered to auto-launch with SteamVR.
    pub fn is_steamvr_autolaunch(&self) -> bool {
        let Some(apps) = self.applications else {
            return false;
        };
        let app_key = CString::new(STEAMVR_APP_KEY).expect("static CString");
        unsafe {
            let tbl = &*apps;
            (tbl.IsApplicationInstalled)(app_key.as_ptr())
                && (tbl.GetApplicationAutoLaunch)(app_key.as_ptr())
        }
    }

    /// Register or unregister WristRig's `manifest.vrmanifest` for SteamVR auto-launch.
    pub fn set_steamvr_autolaunch(&self, enabled: bool) -> Result<bool> {
        let Some(apps) = self.applications else {
            bail!("OpenVR IVRApplications interface unavailable");
        };
        let exe_path = std::env::current_exe().context("failed to resolve current_exe")?;
        let exe_dir = exe_path
            .parent()
            .context("failed to resolve executable directory")?;
        let manifest_path = exe_dir.join("manifest.vrmanifest");
        let exe_name = exe_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("wristrig.exe");

        if enabled {
            let manifest_json = serde_json::json!({
                "source": "builtin",
                "applications": [
                    {
                        "app_key": STEAMVR_APP_KEY,
                        "launch_type": "binary",
                        "binary_path_windows": exe_name,
                        "is_dashboard_overlay": true,
                        "strings": {
                            "en_us": {
                                "name": "WristRig",
                                "description": "SteamVR wrist-mounted modular overlay and app launcher"
                            },
                            "ja_jp": {
                                "name": "WristRig",
                                "description": "SteamVR 手首オーバーレイ＆アプリランチャー"
                            }
                        }
                    }
                ]
            });
            std::fs::write(&manifest_path, serde_json::to_string_pretty(&manifest_json)?)
                .with_context(|| format!("failed to write {}", manifest_path.display()))?;
        }

        let clean_path = manifest_path
            .canonicalize()
            .unwrap_or_else(|_| manifest_path.clone());
        let raw_str = clean_path.to_string_lossy();
        let stripped = raw_str.strip_prefix(r"\\?\").unwrap_or(&raw_str);
        let c_manifest = CString::new(stripped).context("invalid vrmanifest path")?;
        let c_key = CString::new(STEAMVR_APP_KEY).expect("static CString");

        unsafe {
            let tbl = &*apps;
            if enabled {
                let err = (tbl.AddApplicationManifest)(c_manifest.as_ptr(), false);
                if err != 0 {
                    bail!("IVRApplications::AddApplicationManifest failed (code {err})");
                }
                let err2 = (tbl.SetApplicationAutoLaunch)(c_key.as_ptr(), true);
                if err2 != 0 {
                    bail!("IVRApplications::SetApplicationAutoLaunch(true) failed (code {err2})");
                }
                info!(manifest = %stripped, "registered WristRig for SteamVR auto-launch");
            } else {
                let _ = (tbl.SetApplicationAutoLaunch)(c_key.as_ptr(), false);
                let _ = (tbl.RemoveApplicationManifest)(c_manifest.as_ptr());
                info!(manifest = %stripped, "unregistered WristRig from SteamVR auto-launch");
            }
        }
        Ok(self.is_steamvr_autolaunch())
    }
}

const STEAMVR_APP_KEY: &str = "citrand.wristrig";

impl Drop for OpenVrClient {
    fn drop(&mut self) {
        unsafe {
            (self.shutdown_fn)();
        }
    }
}

/// Ensure SteamVR's `steamvr.globalActionSetPriority` setting is enabled so that WristRig's
/// overlay-priority action sets can suppress VRChat / game inputs while hovering a WristRig panel.
unsafe fn ensure_global_action_set_priority(settings: *const VR_IVRSettings_FnTable) {
    let section = CString::new("steamvr").expect("static CString");
    let key = CString::new("globalActionSetPriority").expect("static CString");
    let mut err: EVRSettingsError = 0;
    let enabled = unsafe { ((*settings).GetBool)(section.as_ptr(), key.as_ptr(), &mut err) };
    if err == 0 && enabled {
        info!("SteamVR globalActionSetPriority is already enabled (VR game input suppression active)");
        return;
    }
    let mut set_err: EVRSettingsError = 0;
    unsafe {
        ((*settings).SetBool)(section.as_ptr(), key.as_ptr(), true, &mut set_err);
    }
    if set_err == 0 {
        info!(
            "enabled SteamVR globalActionSetPriority automatically; restart SteamVR once if VR game input suppression does not apply immediately"
        );
    } else {
        warn!(
            code = set_err,
            "failed to enable SteamVR globalActionSetPriority; enable 'Enable global input from overlays' in SteamVR Settings -> Developer"
        );
    }
}

unsafe fn resolve_fn_table<T>(
    get_iface: &libloading::Symbol<FnVRGetGenericInterface>,
    err_desc_fn: Option<&FnVRGetInitErrorDesc>,
    candidates: &[&str],
) -> Result<*const T> {
    let mut last_err = 0;
    for name in candidates {
        let cname = CString::new(*name).expect("static CString");
        let mut err: EVRInitError = 0;
        let ptr = unsafe { get_iface(cname.as_ptr(), &mut err) };
        if err == 0 && !ptr.is_null() {
            return Ok(ptr.cast::<T>());
        }
        last_err = err;
    }

    let desc = unsafe { describe_init_error(err_desc_fn, last_err) };
    bail!(
        "failed to resolve OpenVR interface ({:?}), last error {last_err}: {desc}",
        candidates
    );
}

unsafe fn describe_init_error(
    err_desc_fn: Option<&FnVRGetInitErrorDesc>,
    code: EVRInitError,
) -> String {
    if let Some(f) = err_desc_fn {
        let ptr = unsafe { f(code) };
        if !ptr.is_null() {
            return unsafe { CStr::from_ptr(ptr).to_string_lossy().into_owned() };
        }
    }
    format!("EVRInitError({code})")
}

fn locate_openvr_dll() -> Result<PathBuf> {
    if let Ok(custom) = std::env::var("STEAMVR_OPENVR_DLL") {
        let path = PathBuf::from(custom);
        if path.is_file() {
            return Ok(path);
        }
    }

    let mut candidates = vec![PathBuf::from("openvr_api.dll")];
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("openvr_api.dll"));
        }
    }

    #[cfg(target_os = "windows")]
    {
        candidates.push(PathBuf::from(
            r"C:\Program Files (x86)\Steam\steamapps\common\SteamVR\bin\win64\openvr_api.dll",
        ));
        candidates.push(PathBuf::from(
            r"C:\Program Files\Steam\steamapps\common\SteamVR\bin\win64\openvr_api.dll",
        ));
    }

    for path in &candidates {
        if path.is_file() {
            return Ok(path.clone());
        }
    }

    bail!(
        "could not locate openvr_api.dll (checked {:?}). Ensure SteamVR is installed or set STEAMVR_OPENVR_DLL.",
        candidates
    )
}

/// Build an OpenVR 3x4 transform matrix from Euler angles (degrees, XYZ pitch/yaw/roll) and translation.
pub fn matrix34_from_euler_translation(
    rot_deg: [f32; 3],
    pos: [f32; 3],
) -> HmdMatrix34_t {
    let (px, py, pz) = (
        rot_deg[0].to_radians(),
        rot_deg[1].to_radians(),
        rot_deg[2].to_radians(),
    );
    let (sx, cx) = px.sin_cos();
    let (sy, cy) = py.sin_cos();
    let (sz, cz) = pz.sin_cos();

    // R = Rz * Ry * Rx
    let r00 = cz * cy;
    let r01 = cz * sy * sx - sz * cx;
    let r02 = cz * sy * cx + sz * sx;

    let r10 = sz * cy;
    let r11 = sz * sy * sx + cz * cx;
    let r12 = sz * sy * cx - cz * sx;

    let r20 = -sy;
    let r21 = cy * sx;
    let r22 = cy * cx;

    HmdMatrix34_t {
        m: [
            [r00, r01, r02, pos[0]],
            [r10, r11, r12, pos[1]],
            [r20, r21, r22, pos[2]],
        ],
    }
}

/// Multiply two 3x4 rigid transform matrices (`a * b`).
pub fn matrix34_mul(a: &HmdMatrix34_t, b: &HmdMatrix34_t) -> HmdMatrix34_t {
    let mut out = [[0.0f32; 4]; 3];
    for row in 0..3 {
        for col in 0..3 {
            out[row][col] =
                a.m[row][0] * b.m[0][col] + a.m[row][1] * b.m[1][col] + a.m[row][2] * b.m[2][col];
        }
        out[row][3] = a.m[row][0] * b.m[0][3]
            + a.m[row][1] * b.m[1][3]
            + a.m[row][2] * b.m[2][3]
            + a.m[row][3];
    }
    HmdMatrix34_t { m: out }
}

/// Compute the inverse of a 3x4 rigid transform matrix (`R^T`, `-R^T * t`).
pub fn matrix34_inverse_rigid(a: &HmdMatrix34_t) -> HmdMatrix34_t {
    let r00 = a.m[0][0];
    let r01 = a.m[1][0];
    let r02 = a.m[2][0];
    let r10 = a.m[0][1];
    let r11 = a.m[1][1];
    let r12 = a.m[2][1];
    let r20 = a.m[0][2];
    let r21 = a.m[1][2];
    let r22 = a.m[2][2];

    let tx = a.m[0][3];
    let ty = a.m[1][3];
    let tz = a.m[2][3];

    let itx = -(r00 * tx + r01 * ty + r02 * tz);
    let ity = -(r10 * tx + r11 * ty + r12 * tz);
    let itz = -(r20 * tx + r21 * ty + r22 * tz);

    HmdMatrix34_t {
        m: [
            [r00, r01, r02, itx],
            [r10, r11, r12, ity],
            [r20, r21, r22, itz],
        ],
    }
}

/// Decompose a 3x4 rigid transform matrix into `(rot_deg [x, y, z], pos [x, y, z])`,
/// matching `matrix34_from_euler_translation` (`R = Rz * Ry * Rx`).
pub fn matrix34_to_euler_translation(mat: &HmdMatrix34_t) -> ([f32; 3], [f32; 3]) {
    let pos = [mat.m[0][3], mat.m[1][3], mat.m[2][3]];
    let sy = (-mat.m[2][0]).clamp(-1.0, 1.0);
    let py = sy.asin();
    let cy = py.cos();

    let (px, pz) = if cy.abs() > 1e-5 {
        (mat.m[2][1].atan2(mat.m[2][2]), mat.m[1][0].atan2(mat.m[0][0]))
    } else {
        ((-mat.m[1][2]).atan2(mat.m[1][1]), 0.0)
    };

    ([px.to_degrees(), py.to_degrees(), pz.to_degrees()], pos)
}

/// Extract world position `[x, y, z]` from a 3x4 transform.
pub fn matrix34_translation(mat: &HmdMatrix34_t) -> [f32; 3] {
    [mat.m[0][3], mat.m[1][3], mat.m[2][3]]
}

/// Extract local `+X` axis in world space.
pub fn matrix34_axis_x(mat: &HmdMatrix34_t) -> [f32; 3] {
    [mat.m[0][0], mat.m[1][0], mat.m[2][0]]
}

/// Extract local `+Y` axis in world space.
pub fn matrix34_axis_y(mat: &HmdMatrix34_t) -> [f32; 3] {
    [mat.m[0][1], mat.m[1][1], mat.m[2][1]]
}

/// Extract local `+Z` axis (overlay surface normal) in world space.
pub fn matrix34_axis_z(mat: &HmdMatrix34_t) -> [f32; 3] {
    [mat.m[0][2], mat.m[1][2], mat.m[2][2]]
}

/// Transform a local direction vector (rotation only) into world space.
pub fn matrix34_transform_dir(mat: &HmdMatrix34_t, dir: [f32; 3]) -> [f32; 3] {
    [
        mat.m[0][0] * dir[0] + mat.m[0][1] * dir[1] + mat.m[0][2] * dir[2],
        mat.m[1][0] * dir[0] + mat.m[1][1] * dir[1] + mat.m[1][2] * dir[2],
        mat.m[2][0] * dir[0] + mat.m[2][1] * dir[1] + mat.m[2][2] * dir[2],
    ]
}

/// Extract local `-Z` axis (OpenVR HMD forward view direction) in world space.
pub fn matrix34_forward_neg_z(mat: &HmdMatrix34_t) -> [f32; 3] {
    [-mat.m[0][2], -mat.m[1][2], -mat.m[2][2]]
}
