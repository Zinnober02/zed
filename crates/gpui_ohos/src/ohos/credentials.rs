//! 登录信息的保存。
//!
//! 走系统的 Asset Store：它按别名存一条加密记录，取出时只给持有同一别名的调用方。
//! 这一层只做三件事——写、读、删，别的什么都不碰。
//!
//! 库是动态取的：应用的 API 级别下它一定在，但把整个后端绑死在它上面没有好处，
//! 缺了只该让凭证功能不可用，不该让应用起不来。

use std::ffi::{CStr, c_int, c_void};
use std::os::raw::c_char;
use std::sync::OnceLock;

unsafe extern "C" {
    fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

/// 属性的类型位，决定 `Asset_Attr` 里那个联合体读哪一格。
const TYPE_NUMBER: u32 = 0x2 << 28;
const TYPE_BYTES: u32 = 0x3 << 28;

/// 敏感数据本体。
const TAG_SECRET: u32 = TYPE_BYTES | 0x01;
/// 别名，写读删都靠它找同一条记录。
const TAG_ALIAS: u32 = TYPE_BYTES | 0x02;
/// 什么时候允许读：本机第一次解锁之后。
const TAG_ACCESSIBILITY: u32 = TYPE_NUMBER | 0x03;
/// 账号名。系统没有专门的字段，借一个普通标签存。
const TAG_USERNAME: u32 = TYPE_BYTES | 0x30;
/// 查询结果里要带哪些属性。
const TAG_RETURN_TYPE: u32 = TYPE_NUMBER | 0x40;
/// 已经存在同别名时怎么办：覆盖。
const TAG_CONFLICT_RESOLUTION: u32 = TYPE_NUMBER | 0x44;

/// `ASSET_ACCESSIBILITY_DEVICE_FIRST_UNLOCKED`
const ACCESSIBILITY_FIRST_UNLOCKED: u32 = 1;
/// `ASSET_CONFLICT_OVERWRITE`
const CONFLICT_OVERWRITE: u32 = 0;
/// `ASSET_RETURN_ALL`
const RETURN_ALL: u32 = 0;
/// `ASSET_NOT_FOUND`：没有这条记录，不算失败。
const NOT_FOUND: i32 = 24000002;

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
        const LIBRARY: &CStr = c"libasset_ndk.z.so";
        let lib = dlopen(LIBRARY.as_ptr(), 2);
        if lib.is_null() {
            super::vk::log("[gpui_ohos] asset library not found; credentials unavailable");
            return None;
        }
        macro_rules! sym {
            ($name:literal, $ty:ty) => {{
                let p = dlsym(lib, $name.as_ptr());
                if p.is_null() {
                    super::vk::log(concat!("[gpui_ohos] missing asset symbol: ", stringify!($name)));
                    return None;
                }
                std::mem::transmute::<*mut c_void, $ty>(p)
            }};
        }
        Some(AssetApi {
            add: sym!(
                c"OH_Asset_Add",
                unsafe extern "C" fn(*const AssetAttr, u32) -> i32
            ),
            query: sym!(
                c"OH_Asset_Query",
                unsafe extern "C" fn(*const AssetAttr, u32, *mut AssetResultSet) -> i32
            ),
            remove: sym!(
                c"OH_Asset_Remove",
                unsafe extern "C" fn(*const AssetAttr, u32) -> i32
            ),
            parse_attr: sym!(
                c"OH_Asset_ParseAttr",
                unsafe extern "C" fn(*const AssetResult, u32) -> *mut AssetAttr
            ),
            free_result_set: sym!(
                c"OH_Asset_FreeResultSet",
                unsafe extern "C" fn(*mut AssetResultSet)
            ),
        })
    })
    .as_ref()
}

/// 一条记录的身份就是地址。
///
/// 读与删都只拿得到地址（`read_credentials` 与 `delete_credentials` 的入参只有它），
/// 所以账号名不能进别名，否则按地址找不到那条记录。账号名单独存一列。
///
/// 别名最长 256 字节，超了系统直接拒。两个地址的前 256 字节相同就会互相覆盖，这一层
/// 不做摘要：摘要要用一个跨版本稳定的算法，换算法等于换别名，此前的记录全部读不到。
fn alias(url: &str) -> Vec<u8> {
    let mut bytes = url.as_bytes().to_vec();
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

/// 系统给出的那一列，按字节取出来。
///
/// SAFETY: 调用方保证 `result` 是这次查询返回的一条，`tag` 那一列的联合体里是 blob，
/// 它的指针与长度由系统成对给出。
unsafe fn attr_bytes(api: &AssetApi, result: *const AssetResult, tag: u32) -> Option<Vec<u8>> {
    let attr = unsafe { (api.parse_attr)(result, tag) };
    let attr = unsafe { attr.as_ref() }?;
    let blob = unsafe { &attr.value.blob };
    if blob.data.is_null() {
        return None;
    }
    Some(unsafe { std::slice::from_raw_parts(blob.data, blob.size as usize) }.to_vec())
}

/// 存下一条凭据，同地址的旧记录被覆盖。
pub(crate) async fn write(url: &str, username: &str, password: &[u8]) -> anyhow::Result<()> {
    let Some(api) = api() else {
        anyhow::bail!("the asset store is not available on this system");
    };
    let alias = alias(url);
    let attrs = [
        attr_blob(TAG_ALIAS, &alias),
        attr_blob(TAG_SECRET, password),
        attr_blob(TAG_USERNAME, username.as_bytes()),
        attr_number(TAG_ACCESSIBILITY, ACCESSIBILITY_FIRST_UNLOCKED),
        attr_number(TAG_CONFLICT_RESOLUTION, CONFLICT_OVERWRITE),
    ];
    // SAFETY: 属性数组与它引用的几块字节都活到这次调用结束，而调用只在这个时候读它们。
    let code = unsafe { (api.add)(attrs.as_ptr(), attrs.len() as u32) };
    if code != 0 {
        anyhow::bail!("the asset store refused the credential: code={code}");
    }
    Ok(())
}

/// 取出这个地址上存的账号与密码。没有记录与取不到都是空。
pub(crate) async fn read(url: &str) -> anyhow::Result<Option<(String, Vec<u8>)>> {
    let Some(api) = api() else {
        anyhow::bail!("the asset store is not available on this system");
    };
    let alias = alias(url);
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
    if code == NOT_FOUND {
        return Ok(None);
    }
    if code != 0 {
        anyhow::bail!("the asset store refused the query: code={code}");
    }
    let mut found = None;
    if set.count > 0 {
        // SAFETY: 索引在系统给出的条数之内。
        let result = unsafe { set.results };
        // SAFETY: 同一次查询返回的结果，归属由下面那一次释放收走。
        let (password, username) = unsafe {
            (
                attr_bytes(api, result, TAG_SECRET),
                attr_bytes(api, result, TAG_USERNAME),
            )
        };
        if let (Some(password), Some(username)) = (password, username) {
            found = Some((String::from_utf8_lossy(&username).into_owned(), password));
        }
    }
    // SAFETY: 集合由这次查询分配，交还给它自己的释放函数。
    unsafe { (api.free_result_set)(&mut set) };
    Ok(found)
}

/// 删掉这条记录。没有记录也算成功。
pub(crate) async fn delete(url: &str) -> anyhow::Result<()> {
    let Some(api) = api() else {
        anyhow::bail!("the asset store is not available on this system");
    };
    let alias = alias(url);
    let attrs = [attr_blob(TAG_ALIAS, &alias)];
    // SAFETY: 条件数组活到调用结束。
    let code = unsafe { (api.remove)(attrs.as_ptr(), attrs.len() as u32) };
    if code != 0 && code != NOT_FOUND {
        anyhow::bail!("the asset store refused the removal: code={code}");
    }
    Ok(())
}
