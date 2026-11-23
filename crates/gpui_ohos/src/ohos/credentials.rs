//! 登录信息的保存。
//!
//! 走系统的 Asset Store：它按别名存一条加密记录，取出时只给持有同一别名的调用方。
//! 这一层只做三件事——写、读、删，别的什么都不碰。
//!
//! 库是动态取的：应用的 API 级别下它一定在，但把整个后端绑死在它上面没有好处，
//! 缺了只该让凭证功能不可用，不该让应用起不来。

use std::ffi::{CString, c_int, c_void};
use std::os::raw::c_char;
use std::sync::OnceLock;

unsafe extern "C" {
    fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

/// 属性的类型位，决定 `Asset_Attr` 里那个联合体读哪一格。
const TYPE_BOOL: u32 = 0x1 << 28;
const TYPE_NUMBER: u32 = 0x2 << 28;
const TYPE_BYTES: u32 = 0x3 << 28;

/// 敏感数据本体。
const TAG_SECRET: u32 = TYPE_BYTES | 0x01;
/// 别名，写读删都靠它找同一条记录。
const TAG_ALIAS: u32 = TYPE_BYTES | 0x02;
/// 什么时候允许读：本机第一次解锁之后。
const TAG_ACCESSIBILITY: u32 = TYPE_NUMBER | 0x03;
/// 已经存在同别名时怎么办：覆盖。
const TAG_CONFLICT_RESOLUTION: u32 = TYPE_NUMBER | 0x44;
/// 查询结果里要带哪些属性。
const TAG_RETURN_TYPE: u32 = TYPE_NUMBER | 0x40;

/// `ASSET_ACCESSIBILITY_DEVICE_FIRST_UNLOCKED`
const ACCESSIBILITY_FIRST_UNLOCKED: u32 = 2;
/// `ASSET_CONFLICT_OVERWRITE`
const CONFLICT_OVERWRITE: u32 = 1;
/// `ASSET_RETURN_TYPE_ALL`
const RETURN_ALL: u32 = 0;

#[repr(C)]
struct AssetBlob {
    size: u32,
    data: *mut u8,
}

#[repr(C)]
union AssetValue {
    boolean: bool,
    u32_: u32,
    blob: std::mem::ManuallyDrop<AssetBlob>,
}

#[repr(C)]
struct AssetAttr {
    tag: u32,
    value: AssetValue,
}

#[repr(C)]
struct AssetResult {
    count: u32,
    attrs: *mut AssetAttr,
}

#[repr(C)]
struct AssetResultSet {
    count: u32,
    results: *mut AssetResult,
}

struct AssetApi {
    add: unsafe extern "C" fn(*const AssetAttr, u32) -> i32,
    query: unsafe extern "C" fn(*const AssetAttr, u32, *mut AssetResultSet) -> i32,
    remove: unsafe extern "C" fn(*const AssetAttr, u32) -> i32,
    parse_attr: unsafe extern "C" fn(*const AssetResult, u32) -> *mut AssetAttr,
    free_result_set: unsafe extern "C" fn(*mut AssetResultSet),
}

static API: OnceLock<Option<AssetApi>> = OnceLock::new();

fn api() -> Option<&'static AssetApi> {
    API.get_or_init(|| unsafe {
        let lib = dlopen(CString::new("libasset_ndk.z.so").unwrap().as_ptr(), 2);
        if lib.is_null() {
            super::vk::log("[gpui_ohos] asset library not found; credentials unavailable");
            return None;
        }
        macro_rules! sym {
            ($name:literal, $ty:ty) => {{
                let p = dlsym(lib, CString::new($name).unwrap().as_ptr());
                if p.is_null() {
                    super::vk::log(concat!("[gpui_ohos] missing asset symbol: ", $name));
                    return None;
                }
                std::mem::transmute::<*mut c_void, $ty>(p)
            }};
        }
        Some(AssetApi {
            add: sym!(
                "OH_Asset_Add",
                unsafe extern "C" fn(*const AssetAttr, u32) -> i32
            ),
            query: sym!(
                "OH_Asset_Query",
                unsafe extern "C" fn(*const AssetAttr, u32, *mut AssetResultSet) -> i32
            ),
            remove: sym!(
                "OH_Asset_Remove",
                unsafe extern "C" fn(*const AssetAttr, u32) -> i32
            ),
            parse_attr: sym!(
                "OH_Asset_ParseAttr",
                unsafe extern "C" fn(*const AssetResult, u32) -> *mut AssetAttr
            ),
            free_result_set: sym!(
                "OH_Asset_FreeResultSet",
                unsafe extern "C" fn(*mut AssetResultSet)
            ),
        })
    })
    .as_ref()
}

/// 一条记录的身份：用户名加主机。
///
/// 上游按 URL 区分，但同一条地址上可以有多个账号，只用 URL 会让后登录的覆盖先登录的。
fn alias(url: &str, username: &str) -> Vec<u8> {
    let mut bytes = format!("{url}\u{1f}{username}").into_bytes();
    // 别名最长 256 字节，超了系统直接拒；截断不会撞车，因为它只是身份的一部分。
    bytes.truncate(256);
    bytes
}

fn attr_blob(tag: u32, bytes: &[u8]) -> AssetAttr {
    AssetAttr {
        tag,
        value: AssetValue {
            blob: std::mem::ManuallyDrop::new(AssetBlob {
                size: bytes.len() as u32,
                data: bytes.as_ptr() as *mut u8,
            }),
        },
    }
}

fn attr_number(tag: u32, value: u32) -> AssetAttr {
    AssetAttr {
        tag,
        value: AssetValue { u32_: value },
    }
}

/// 存下一条凭据，同别名的旧记录被覆盖。
pub(crate) async fn write(url: &str, username: &str, password: &[u8]) -> anyhow::Result<()> {
    let Some(api) = api() else {
        anyhow::bail!("the asset store is not available on this system");
    };
    let alias = alias(url, username);
    let attrs = [
        attr_blob(TAG_ALIAS, &alias),
        attr_blob(TAG_SECRET, password),
        attr_number(TAG_ACCESSIBILITY, ACCESSIBILITY_FIRST_UNLOCKED),
        attr_number(TAG_CONFLICT_RESOLUTION, CONFLICT_OVERWRITE),
    ];
    // SAFETY: 属性数组与它引用的两块字节都活到这次调用结束，而调用只在这个时候读它们。
    let code = unsafe { (api.add)(attrs.as_ptr(), attrs.len() as u32) };
    if code != 0 {
        anyhow::bail!("the asset store refused the credential: code={code}");
    }
    Ok(())
}

/// 取出这个地址上这个账号存的密码。没有记录与取不到都是空。
pub(crate) async fn read(url: &str, username: &str) -> anyhow::Result<Option<Vec<u8>>> {
    let Some(api) = api() else {
        anyhow::bail!("the asset store is not available on this system");
    };
    let alias = alias(url, username);
    let attrs = [
        attr_blob(TAG_ALIAS, &alias),
        attr_number(TAG_RETURN_TYPE, RETURN_ALL),
    ];
    let mut set = AssetResultSet {
        count: 0,
        results: std::ptr::null_mut(),
    };
    // SAFETY: 查询条件与答案结构都由这次调用持有，函数只写它给出的那两个指针。
    let code = unsafe { (api.query)(attrs.as_ptr(), attrs.len() as u32, &mut set) };
    // 24000002 是「没找到」；它不算失败，只是没有这条记录。
    if code == 24000002 {
        return Ok(None);
    }
    if code != 0 {
        anyhow::bail!("the asset store refused the query: code={code}");
    }
    let mut secret = None;
    for index in 0..set.count {
        // SAFETY: 索引在系统给出的条数之内。
        let result = unsafe { set.results.add(index as usize) };
        // SAFETY: 同上，这一条由系统填好。
        let attr = unsafe { (api.parse_attr)(result, TAG_SECRET) };
        if let Some(attr) = unsafe { attr.as_ref() } {
            // SAFETY: 标签是 SECRET，联合体里是 blob，它的长度由系统给出。
            let blob = unsafe { &attr.value.blob };
            if !blob.data.is_null() {
                // SAFETY: 系统给出的数据指针与长度成对。
                let bytes = unsafe { std::slice::from_raw_parts(blob.data, blob.size as usize) };
                secret = Some(bytes.to_vec());
            }
        }
    }
    // SAFETY: 集合由这次查询分配，交还给它自己的释放函数。
    unsafe { (api.free_result_set)(&mut set) };
    Ok(secret)
}

/// 删掉这条记录。没有记录也算成功。
pub(crate) async fn delete(url: &str, username: &str) -> anyhow::Result<()> {
    let Some(api) = api() else {
        anyhow::bail!("the asset store is not available on this system");
    };
    let alias = alias(url, username);
    let attrs = [attr_blob(TAG_ALIAS, &alias)];
    // SAFETY: 条件数组活到调用结束。
    let code = unsafe { (api.remove)(attrs.as_ptr(), attrs.len() as u32) };
    if code != 0 && code != 24000002 {
        anyhow::bail!("the asset store refused the removal: code={code}");
    }
    Ok(())
}
