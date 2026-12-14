//! AMD Display Library (`atiadlxx.dll`, installed in System32 by the AMD graphics driver), loaded
//! at runtime. Reads an AMD GPU's temperature, usage, power and graphics clock through ADL2.
//!
//! Constant values and struct layouts follow AMD's MIT-licensed Display Library headers
//! (`adl_defines.h`, `adl_structures.h`, `adl_sdk.h`).

use std::ffi::{CStr, c_char, c_void};
use std::io;

use super::Values;
use crate::win::Library;

const ADL_OK: i32 = 0;
const ADL_MAX_PATH: usize = 256;
const ADL_PMLOG_MAX_SENSORS: usize = 256;

/// AMD's PCI vendor ID. ADL2 reports it in decimal (`1002`) in `AdapterInfo.iVendorID` on Windows,
/// while some older interfaces use the hexadecimal PCI ID (`0x1002`).
const ADL_VENDOR_ID_DEC: i32 = 1002;
const ADL_VENDOR_ID_HEX: i32 = 0x1002;

/// `ADL_PMLOG_SENSORS` indices from `adl_defines.h`.
const PMLOG_CLK_GFXCLK: usize = 1;
const PMLOG_TEMPERATURE_EDGE: usize = 8;
const PMLOG_INFO_ACTIVITY_GFX: usize = 19;
const PMLOG_ASIC_POWER: usize = 23;
const PMLOG_TEMPERATURE_HOTSPOT: usize = 27;
const PMLOG_TEMPERATURE_GFX: usize = 28;
const PMLOG_GFX_POWER: usize = 30;
const PMLOG_BOARD_POWER: usize = 73;

/// `ADL_OD6_GET_CURRENT_POWER_TOTAL` (total board power in 1/256 W units).
const OD6_POWER_TOTAL: i32 = 0;

type Context = *mut c_void;
type MallocCallback = unsafe extern "system" fn(i32) -> *mut c_void;

type MainControlCreateFn = unsafe extern "C" fn(MallocCallback, i32, *mut Context) -> i32;
type MainControlDestroyFn = unsafe extern "C" fn(Context) -> i32;
type NumberOfAdaptersGetFn = unsafe extern "C" fn(Context, *mut i32) -> i32;
type AdapterInfoGetFn = unsafe extern "C" fn(Context, *mut AdapterInfo, i32) -> i32;
type QueryPmLogDataGetFn = unsafe extern "C" fn(Context, i32, *mut PmLogDataOutput) -> i32;
type Od6CurrentPowerGetFn = unsafe extern "C" fn(Context, i32, i32, *mut i32) -> i32;

unsafe extern "C" {
    fn malloc(size: usize) -> *mut c_void;
}

/// `ADL_MAIN_MALLOC_CALLBACK`: ADL requires a non-null allocator callback when creating a context.
unsafe extern "system" fn adl_alloc(size: i32) -> *mut c_void {
    match usize::try_from(size) {
        Ok(bytes) if bytes > 0 => unsafe { malloc(bytes) },
        _ => std::ptr::null_mut(),
    }
}

/// `AdapterInfo` from `adl_structures.h` (Windows layout).
#[repr(C)]
#[derive(Clone)]
struct AdapterInfo {
    size: i32,
    adapter_index: i32,
    udid: [c_char; ADL_MAX_PATH],
    bus_number: i32,
    device_number: i32,
    function_number: i32,
    vendor_id: i32,
    adapter_name: [c_char; ADL_MAX_PATH],
    display_name: [c_char; ADL_MAX_PATH],
    present: i32,
    exist: i32,
    driver_path: [c_char; ADL_MAX_PATH],
    driver_path_ext: [c_char; ADL_MAX_PATH],
    pnp_string: [c_char; ADL_MAX_PATH],
    os_display_index: i32,
}

impl Default for AdapterInfo {
    fn default() -> Self {
        Self {
            size: size_of::<Self>() as i32,
            adapter_index: 0,
            udid: [0; ADL_MAX_PATH],
            bus_number: 0,
            device_number: 0,
            function_number: 0,
            vendor_id: 0,
            adapter_name: [0; ADL_MAX_PATH],
            display_name: [0; ADL_MAX_PATH],
            present: 0,
            exist: 0,
            driver_path: [0; ADL_MAX_PATH],
            driver_path_ext: [0; ADL_MAX_PATH],
            pnp_string: [0; ADL_MAX_PATH],
            os_display_index: 0,
        }
    }
}

/// `ADLSingleSensorData` from `adl_structures.h`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SingleSensorData {
    supported: i32,
    value: i32,
}

/// `ADLPMLogDataOutput` from `adl_structures.h`.
#[repr(C)]
struct PmLogDataOutput {
    size: i32,
    sensors: [SingleSensorData; ADL_PMLOG_MAX_SENSORS],
}

impl PmLogDataOutput {
    fn new() -> Self {
        Self {
            size: size_of::<Self>() as i32,
            sensors: [SingleSensorData::default(); ADL_PMLOG_MAX_SENSORS],
        }
    }
}

/// Owns an `ADL_CONTEXT_HANDLE` and closes it on drop, including on early return from [`Adl::open`].
struct AdlContext {
    raw: Context,
    destroy: MainControlDestroyFn,
    // Last: `destroy` lives in this library.
    _library: Library,
}

impl Drop for AdlContext {
    fn drop(&mut self) {
        unsafe { (self.destroy)(self.raw) };
    }
}

pub struct Adl {
    adapter_index: i32,
    adapter_name: Option<String>,
    query_pmlog: QueryPmLogDataGetFn,
    od6_power: Option<Od6CurrentPowerGetFn>,
    // Last: the function pointers above live in the library held by `context`.
    context: AdlContext,
}

impl Adl {
    /// Opens ADL2 and selects the AMD adapter matching `pci_device_id` (from D3DKMT), falling back
    /// to the first AMD adapter when no PNP string matches. Returns an error if ADL2 cannot read
    /// live sensor values so the caller can fall back to D3DKMT.
    pub fn open(pci_device_id: u32) -> io::Result<Self> {
        let library = Library::system("atiadlxx.dll")?;
        // SAFETY: the types match the signatures in adl_sdk.h.
        let symbols = unsafe {
            (|| {
                Some((
                    library.symbol::<MainControlCreateFn>(c"ADL2_Main_Control_Create")?,
                    library.symbol::<MainControlDestroyFn>(c"ADL2_Main_Control_Destroy")?,
                    library
                        .symbol::<NumberOfAdaptersGetFn>(c"ADL2_Adapter_NumberOfAdapters_Get")?,
                    library.symbol::<AdapterInfoGetFn>(c"ADL2_Adapter_AdapterInfo_Get")?,
                    library.symbol::<QueryPmLogDataGetFn>(c"ADL2_New_QueryPMLogData_Get")?,
                ))
            })()
        };
        let (create, destroy, num_adapters_fn, adapter_info_fn, query_pmlog) =
            symbols.ok_or_else(|| io::Error::other("atiadlxx.dll is missing expected exports"))?;
        // Optional: older Polaris/GCN cards report power through Overdrive 6.
        // SAFETY: the signature matches ADL2_Overdrive6_CurrentPower_Get in adl_sdk.h.
        let od6_power =
            unsafe { library.symbol::<Od6CurrentPowerGetFn>(c"ADL2_Overdrive6_CurrentPower_Get") };

        let mut raw_context: Context = std::ptr::null_mut();
        // Pass `iEnumConnectedAdapters = 0` so adapters are still visible when the display is off
        // or when running inside a Windows service (Session 0).
        check_non_negative(
            unsafe { create(adl_alloc, 0, &mut raw_context) },
            "ADL2_Main_Control_Create",
        )?;
        if raw_context.is_null() {
            return Err(io::Error::other(
                "ADL2_Main_Control_Create returned a null context",
            ));
        }
        let context = AdlContext {
            raw: raw_context,
            destroy,
            _library: library,
        };

        let mut count = 0i32;
        check_ok(
            unsafe { num_adapters_fn(context.raw, &mut count) },
            "ADL2_Adapter_NumberOfAdapters_Get",
        )?;
        let count = usize::try_from(count)
            .ok()
            .filter(|&value| value > 0)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no ADL adapters found"))?;

        let mut adapters = vec![AdapterInfo::default(); count];
        let byte_size = i32::try_from(adapters.len() * size_of::<AdapterInfo>())
            .map_err(|_| io::Error::other("ADL adapter list too large"))?;
        check_ok(
            unsafe { adapter_info_fn(context.raw, adapters.as_mut_ptr(), byte_size) },
            "ADL2_Adapter_AdapterInfo_Get",
        )?;

        let (adapter_index, adapter_name) = pick_adapter(&adapters, pci_device_id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no AMD ADL adapter found"))?;

        let adl = Self {
            adapter_index,
            adapter_name,
            query_pmlog,
            od6_power,
            context,
        };
        // Confirm PMLog actually yields live telemetry on this card; older GPUs without PMLog
        // fall back to D3DKMT cleanly instead of losing temperature and usage.
        let probe = adl.read();
        if probe.temp.is_none() {
            return Err(io::Error::other("ADL PMLog returned no temperature"));
        }
        Ok(adl)
    }

    pub fn name(&self) -> Option<String> {
        self.adapter_name.clone()
    }

    /// Fields ADL cannot read on this card are `None`.
    pub fn read(&self) -> Values {
        let mut pmlog = PmLogDataOutput::new();
        let status =
            unsafe { (self.query_pmlog)(self.context.raw, self.adapter_index, &mut pmlog) };
        let mut values = if status >= ADL_OK {
            decode_pmlog(&pmlog.sensors)
        } else {
            Values::default()
        };
        if values.power.is_none()
            && let Some(od6_power) = self.od6_power
        {
            let mut raw = 0i32;
            let od6_status = unsafe {
                od6_power(
                    self.context.raw,
                    self.adapter_index,
                    OD6_POWER_TOTAL,
                    &mut raw,
                )
            };
            if od6_status == ADL_OK {
                values.power = od6_watts(raw);
            }
        }
        values
    }
}

fn is_amd_vendor(vendor_id: i32) -> bool {
    vendor_id == ADL_VENDOR_ID_DEC || vendor_id == ADL_VENDOR_ID_HEX
}

fn c_array_to_string(buf: &[c_char; ADL_MAX_PATH]) -> String {
    // Guarantee NUL termination even if a driver wrote all 256 bytes.
    if buf.contains(&0) {
        // SAFETY: `buf` contains a NUL byte within its bounds.
        unsafe { CStr::from_ptr(buf.as_ptr()) }
            .to_string_lossy()
            .trim()
            .to_owned()
    } else {
        let bytes: Vec<u8> = buf.iter().map(|&ch| ch as u8).collect();
        String::from_utf8_lossy(&bytes).trim().to_owned()
    }
}

fn pnp_matches_device_id(pnp: &str, pci_device_id: u32) -> bool {
    if pci_device_id == 0 {
        return false;
    }
    let needle = format!("dev_{pci_device_id:04x}");
    pnp.to_ascii_lowercase().contains(&needle)
}

/// Picks the AMD adapter whose PNP string matches `pci_device_id`, preferring active adapters and
/// falling back to the first existing AMD adapter.
fn pick_adapter(adapters: &[AdapterInfo], pci_device_id: u32) -> Option<(i32, Option<String>)> {
    let mut best: Option<(bool, bool, bool, i32, Option<String>)> = None;
    for adapter in adapters {
        if !is_amd_vendor(adapter.vendor_id) {
            continue;
        }
        let pnp = c_array_to_string(&adapter.pnp_string);
        let matched = pnp_matches_device_id(&pnp, pci_device_id);
        let present = adapter.present != 0;
        let exist = adapter.exist != 0;
        let key = (matched, present, exist);
        if best
            .as_ref()
            .is_none_or(|&(bm, bp, be, _, _)| key > (bm, bp, be))
        {
            let name = c_array_to_string(&adapter.adapter_name);
            let name = (!name.is_empty()).then_some(name);
            best = Some((matched, present, exist, adapter.adapter_index, name));
        }
    }
    best.map(|(_, _, _, index, name)| (index, name))
}

/// Decodes temperature, usage, power and core clock from `ADLPMLogDataOutput.sensors`.
fn decode_pmlog(sensors: &[SingleSensorData; ADL_PMLOG_MAX_SENSORS]) -> Values {
    let positive = |index: usize| -> Option<f32> {
        let entry = sensors[index];
        (entry.supported != 0 && entry.value > 0).then_some(entry.value as f32)
    };
    let non_negative = |index: usize| -> Option<f32> {
        let entry = sensors[index];
        (entry.supported != 0 && entry.value >= 0).then_some(entry.value as f32)
    };

    let temp = positive(PMLOG_TEMPERATURE_EDGE)
        .or_else(|| positive(PMLOG_TEMPERATURE_GFX))
        .or_else(|| positive(PMLOG_TEMPERATURE_HOTSPOT))
        .filter(|&celsius| celsius <= 150.0);
    let usage = non_negative(PMLOG_INFO_ACTIVITY_GFX).map(|pct| pct.min(100.0));
    // RDNA 3+ reports total board power in BOARD_POWER; older RDNA/Vega cards use ASIC or GFX power.
    let power = positive(PMLOG_BOARD_POWER)
        .or_else(|| positive(PMLOG_ASIC_POWER))
        .or_else(|| positive(PMLOG_GFX_POWER));
    let freq = positive(PMLOG_CLK_GFXCLK);

    Values {
        temp,
        usage,
        power,
        freq,
    }
}

/// Overdrive 6 power is reported in 1/256 W steps; 0 means unsupported on newer GPUs.
fn od6_watts(raw: i32) -> Option<f32> {
    (raw > 0).then(|| raw as f32 / 256.0)
}

fn check_ok(status: i32, what: &str) -> io::Result<()> {
    if status == ADL_OK {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "{what} failed (ADL error {status})"
        )))
    }
}

fn check_non_negative(status: i32, what: &str) -> io::Result<()> {
    if status >= ADL_OK {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "{what} failed (ADL error {status})"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_cstr(dst: &mut [c_char; ADL_MAX_PATH], text: &str) {
        for (slot, &byte) in dst.iter_mut().zip(text.as_bytes()) {
            *slot = byte as c_char;
        }
    }

    #[test]
    fn struct_layouts_match_adl_headers() {
        assert_eq!(size_of::<AdapterInfo>(), 1572);
        assert_eq!(size_of::<SingleSensorData>(), 8);
        assert_eq!(size_of::<PmLogDataOutput>(), 4 + ADL_PMLOG_MAX_SENSORS * 8);
    }

    #[test]
    fn pnp_matching_distinguishes_discrete_from_integrated() {
        let mut igpu = AdapterInfo {
            adapter_index: 0,
            vendor_id: ADL_VENDOR_ID_DEC,
            present: 1,
            exist: 1,
            ..Default::default()
        };
        write_cstr(&mut igpu.adapter_name, "AMD Radeon(TM) Graphics");
        write_cstr(&mut igpu.pnp_string, r"PCI\VEN_1002&DEV_164E&SUBSYS_0000");

        let mut dgpu = AdapterInfo {
            adapter_index: 3,
            vendor_id: ADL_VENDOR_ID_DEC,
            present: 1,
            exist: 1,
            ..Default::default()
        };
        write_cstr(&mut dgpu.adapter_name, "AMD Radeon RX 7800 XT");
        write_cstr(
            &mut dgpu.pnp_string,
            r"PCI\VEN_1002&DEV_747E&SUBSYS_78011EAE&REV_C8\6&12F282CD&0&00000019",
        );

        let picked = pick_adapter(&[igpu, dgpu], 0x747E);
        assert_eq!(picked, Some((3, Some("AMD Radeon RX 7800 XT".into()))));
    }

    #[test]
    fn pmlog_prefers_board_power_then_asic_then_gfx() {
        let mut sensors = [SingleSensorData::default(); ADL_PMLOG_MAX_SENSORS];
        sensors[PMLOG_TEMPERATURE_EDGE] = SingleSensorData {
            supported: 1,
            value: 58,
        };
        sensors[PMLOG_INFO_ACTIVITY_GFX] = SingleSensorData {
            supported: 1,
            value: 76,
        };
        sensors[PMLOG_CLK_GFXCLK] = SingleSensorData {
            supported: 1,
            value: 1272,
        };
        sensors[PMLOG_GFX_POWER] = SingleSensorData {
            supported: 1,
            value: 80,
        };
        assert_eq!(decode_pmlog(&sensors).power, Some(80.0));

        sensors[PMLOG_ASIC_POWER] = SingleSensorData {
            supported: 1,
            value: 95,
        };
        assert_eq!(decode_pmlog(&sensors).power, Some(95.0));

        sensors[PMLOG_BOARD_POWER] = SingleSensorData {
            supported: 1,
            value: 110,
        };
        let decoded = decode_pmlog(&sensors);
        assert_eq!(decoded.temp, Some(58.0));
        assert_eq!(decoded.usage, Some(76.0));
        assert_eq!(decoded.power, Some(110.0));
        assert_eq!(decoded.freq, Some(1272.0));
    }

    #[test]
    fn pmlog_accepts_zero_usage_and_ignores_unsupported() {
        let mut sensors = [SingleSensorData::default(); ADL_PMLOG_MAX_SENSORS];
        sensors[PMLOG_TEMPERATURE_HOTSPOT] = SingleSensorData {
            supported: 1,
            value: 44,
        };
        sensors[PMLOG_INFO_ACTIVITY_GFX] = SingleSensorData {
            supported: 1,
            value: 0,
        };
        sensors[PMLOG_BOARD_POWER] = SingleSensorData {
            supported: 0,
            value: 999,
        };
        let decoded = decode_pmlog(&sensors);
        assert_eq!(decoded.temp, Some(44.0));
        assert_eq!(decoded.usage, Some(0.0));
        assert_eq!(decoded.power, None);
        assert_eq!(decoded.freq, None);
    }

    #[test]
    fn od6_power_units() {
        assert_eq!(od6_watts(0), None);
        assert_eq!(od6_watts(-1), None);
        assert_eq!(od6_watts(256 * 75 + 128), Some(75.5));
    }

    #[test]
    fn missing_library_is_an_error() {
        if !std::path::Path::new(r"C:\Windows\System32\atiadlxx.dll").is_file() {
            assert!(Adl::open(0).is_err());
        }
    }
}
