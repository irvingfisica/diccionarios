use serde::{Serialize,Deserialize};
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, ACCEPT_LANGUAGE, CACHE_CONTROL, PRAGMA, USER_AGENT};
use std::time::Duration;
use std::path::{Path,PathBuf};
use std::io::{Read,BufReader,Cursor};
use std::collections::{HashMap,BTreeMap};
use futures::stream::{self, StreamExt};
use tauri::State;
use std::sync::Mutex;
use polars::prelude::*;
use serde_json::Value;
use std::fs::File;
use chardetng::{EncodingDetector,Iso2022JpDetection, Utf8Detection};
use tokio::io::AsyncReadExt;
use russh_sftp::client::SftpSession;

fn cliente_ckan() -> Result<reqwest::Client, String> {
    let mut headers = HeaderMap::new();

    headers.insert(USER_AGENT, HeaderValue::from_static(
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
             AppleWebKit/537.36 (KHTML, like Gecko) \
             Chrome/122.0.0.0 Safari/537.36"));

    headers.insert(
        ACCEPT,
        HeaderValue::from_static(
            "application/json, text/plain, */*"
        ),
    );

    headers.insert(
        ACCEPT_LANGUAGE,
        HeaderValue::from_static(
            "es-MX,es;q=0.9,en;q=0.8"
        ),
    );

    headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_static("no-cache"),
    );

    headers.insert(
        PRAGMA,
        HeaderValue::from_static("no-cache"),
    );

    reqwest::Client::builder().default_headers(headers)
        .gzip(true)
        .brotli(true)
        .deflate(true)
        .tcp_keepalive(Duration::from_secs(30))
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(60))
        .build().map_err(|e| e.to_string())
}

#[derive(Deserialize)]
struct CkanResponse<T> {
    success: bool,
    result: T
}

#[derive(Debug, Deserialize)]
struct PackageSearchResponse {
    count: usize,
    results: Vec<Conjunto>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Institucion {
    pub id: String,
    pub name: String,
    pub display_name: String
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CacheInstituciones {
    pub instituciones: Vec<Institucion>
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Conjunto {
    pub id: String,
    pub name: String,
    pub title: String,
    #[serde(default)]
    pub institucion: String,
    pub resources: Vec<Resource>
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Resource {
    id: String,
    name: String,
    description: String,
    url: String,
}

pub struct ContenedorDatos {
    pub dataframe: Mutex<Option<DataFrame>>,
    pub dicchelp: Mutex<Option<DataFrame>>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy)]
pub enum TipoColumna {
    Numero,
    Coordenada,
    Fecha,
    Texto,
}

impl TipoColumna {
    pub fn to_polartype(&self) -> DataType {
        match self {
            TipoColumna::Numero => DataType::Float64,
            TipoColumna::Fecha => DataType::Date,
            TipoColumna::Texto => DataType::String,
            TipoColumna::Coordenada => DataType::Float64
        }
    }

    pub fn from_polartype(dt: &DataType, coord: bool) -> Self {
        match dt {
            DataType::Float64 => {
                if coord {TipoColumna::Coordenada } else { TipoColumna::Numero}}
            DataType::Int64 => {
                if coord {TipoColumna::Coordenada } else { TipoColumna::Numero}}
            DataType::Date => TipoColumna::Fecha,
            _ => TipoColumna::Texto
        }
    }
}

#[derive(Serialize)]
pub struct Reporte {
    pub total_filas: usize,
    pub columnas: Vec<String>,
    pub esquema: BTreeMap<String, TipoColumna>,
}

#[derive(Serialize)]
struct DiccionarioFila {
    columna: Option<String>,
    tipo: Option<String>,
    etiqueta: Option<String>,
    descripcion: Option<String>
}

#[derive(Serialize, Deserialize)]
struct FieldInfo {
    label: Option<String>,
    notes: Option<String>,
    type_override: Option<String>
}

#[derive(Serialize, Deserialize)]
struct DatastoreField {
    id: Option<String>,
    #[serde(rename = "type")]
    field_type: Option<String>,
    info: FieldInfo
}

#[derive(Serialize, Deserialize)]
struct DatastoreRequest {
    resource_id: String,
    force: bool,
    fields: Vec<DatastoreField>
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(ContenedorDatos {
            dataframe: Mutex::new(None),
            dicchelp: Mutex::new(None),
        })
        .invoke_handler(tauri::generate_handler![
            obtener_instituciones,
            obtener_conjuntos,
            leer_base,
            leer_dicc,
            obtener_bloque,
            enviar_datos
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[tauri::command]
async fn enviar_datos(apikey: String, datos: DatastoreRequest) -> Result<Value, String> {
    let cliente = cliente_ckan()?;

    let respuesta = cliente.post("https://www.datos.gob.mx/api/3/action/datastore_create")
            .header("Authorization", apikey)
            .json(&datos)
            .send()
            .await
            .map_err(|e| e.to_string())?
            .error_for_status()
            .map_err(|e| e.to_string())?;

            let valor: Value = respuesta
            .json()
            .await
            .map_err(|e| e.to_string())?;

        Ok(valor)
}

#[tauri::command]
async fn leer_dicc(ruta: String, state: State<'_, ContenedorDatos>) -> Result<Vec<DiccionarioFila>, String> {
    let path = Path::new(&ruta);
    if !path.exists() {
        return Err("El archivo no existe.".to_string());
    }

    let file = File::open(&ruta).map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(file);
    let mut buffer_inicio = vec![0; 4096];
    let bytes_leidos =  reader.read(&mut buffer_inicio).map_err(|e| e.to_string())?;

    let mut file_completo = File::open(&ruta).map_err(|e| e.to_string())?;
    let mut bytes_puros = Vec::new();
    file_completo.read_to_end(&mut bytes_puros).map_err(|e| e.to_string())?;

    let (texto_convertido, _encod, tuviera_errores) = encoding_rs::UTF_8.decode(&bytes_puros);

    let contenido_final = if tuviera_errores {
        let mut detector = EncodingDetector::new(Iso2022JpDetection::Deny);
        detector.feed(&buffer_inicio[..bytes_leidos], true);
        let encoding_alternativo = detector.guess(None, Utf8Detection::Allow);

        let (texto_alt, _encalt, _err) = encoding_alternativo.decode(&bytes_puros);

        texto_alt.into_owned()
    } else {
        texto_convertido.into_owned()
    };

    let mut header_cursor = Cursor::new(contenido_final.clone());

    let extractor_headers = CsvReader::new(&mut header_cursor).with_options(
            CsvReadOptions::default()
            .with_has_header(true)
            .with_n_rows(Some(0))
            .with_infer_schema_length(Some(0))
        );

    let df_headers = extractor_headers.finish().map_err(|e| format!("Error al mapear columnas: {}", e))?;
    let ncols = df_headers.width();
    let types = vec![DataType::String;ncols];

    let cursor = Cursor::new(contenido_final);

    let df = CsvReader::new(cursor)
        .with_options(
            CsvReadOptions::default()
            .with_has_header(true)
            .with_dtype_overwrite(Some(Arc::new(types)))
        )
        .finish()
        .map_err(|e| e.to_string())?;

    let ncols = df.width();
    
    if ncols < 4 {
        return Err(format!(
            "El archivo CSV no tiene suficientes columnas. Se requieren 4, pero se encontraron {}.",
            ncols
        ));
    }

    let columnas = df
        .select_at_idx(0)
        .ok_or_else(|| "No se pudo obtener la columna 0".to_string())?
        .str()
        .map_err(|e| e.to_string())?;

    let tipos = df
        .select_at_idx(1)
        .ok_or_else(|| "No se pudo obtener la columna 1".to_string())?
        .str()
        .map_err(|e| e.to_string())?;

    let etiquetas = df
        .select_at_idx(2)
        .ok_or_else(|| "No se pudo obtener la columna 2".to_string())?
        .str()
        .map_err(|e| e.to_string())?;

    let descripciones = df
        .select_at_idx(3)
        .ok_or_else(|| "No se pudo obtener la columna 3".to_string())?
        .str()
        .map_err(|e| e.to_string())?;

    let mut salida = Vec::new();

    for i in 0..df.height() {
        // Excel suele exportar miles de filas vacías (",,,"); sin nombre de columna la fila no sirve.
        let columna = match columnas.get(i).map(str::trim) {
            Some(c) if !c.is_empty() => c.to_string(),
            _ => continue,
        };

        salida.push(DiccionarioFila {
            columna: Some(columna),
            tipo: tipos.get(i).map(|s| s.to_string()),
            etiqueta: etiquetas.get(i).map(|s| s.to_string()),
            descripcion: descripciones.get(i).map(|s| s.to_string()),
        });
    }

    *state
        .dicchelp
        .lock()
        .map_err(|_| "Error al bloquear estado")? = Some(df);

    Ok(salida)
}

const FILAS_MUESTRA: usize = 25;

// Lee solo el encabezado y las primeras `filas` del CSV; el resto del archivo no se transfiere.
async fn descargar_muestra(repo: &RepoConexion, ruta_remota: &str, filas: usize) -> Result<Vec<u8>, String> {
    let mut archivo = repo.sftp
        .open(ruta_remota)
        .await
        .map_err(|e| format!("Error abriendo archivo remoto {ruta_remota}: {:?}", e))?;

    let mut bytes = Vec::new();
    let mut saltos = 0;
    let mut en_comillas = false;
    let mut chunk = vec![0u8; 64 * 1024];

    loop {
        let leidos = archivo.read(&mut chunk).await.map_err(|e| e.to_string())?;
        if leidos == 0 {
            break;
        }

        let inicio = bytes.len();
        bytes.extend_from_slice(&chunk[..leidos]);

        for i in inicio..bytes.len() {
            match bytes[i] {
                b'"' => en_comillas = !en_comillas,
                b'\n' if !en_comillas => {
                    saltos += 1;
                    // encabezado + `filas` registros
                    if saltos > filas {
                        bytes.truncate(i + 1);
                        return Ok(bytes);
                    }
                }
                _ => {}
            }
        }
    }

    Ok(bytes)
}

#[tauri::command]
async fn leer_base(url: String, host: String, usuario: String, state: State<'_, ContenedorDatos>) -> Result<Reporte, String> {
    let ruta_remota = ruta_privada(&url)?;

    let repo = conectar_repo(&host, &usuario).await.map_err(|e|format!("No se pudo conectar al repo {e}"))?;
    let descarga = descargar_muestra(&repo, &ruta_remota, FILAS_MUESTRA).await;
    destruir(repo).await;
    let bytes = descarga?;

    let mut header_cursor = Cursor::new(bytes.clone());

    let extractor_headers = CsvReader::new(&mut header_cursor).with_options(
            CsvReadOptions::default()
            .with_has_header(true)
            .with_n_rows(Some(0))
            .with_infer_schema_length(Some(0))
        );

    let df_headers = extractor_headers.finish().map_err(|e| format!("Error al mapear columnas: {}", e))?;
    let ncols = df_headers.width();
    let types = vec![DataType::String;ncols];

    let cursor = Cursor::new(bytes);

    let mut df = CsvReader::new(cursor)
        .with_options(
            CsvReadOptions::default()
            .with_has_header(true)
            .with_dtype_overwrite(Some(Arc::new(types)))
        )
        .finish()
        .map_err(|e| e.to_string())?;

    df = castear_frame(df, TipoColumna::Fecha);
    df = castear_frame(df, TipoColumna::Numero);

    let mut esquema = BTreeMap::new();
    for col in df.columns() {
        let nombre_columna = col.name().to_string();
        let tipo_final = TipoColumna::from_polartype(col.dtype(), false);
        esquema.insert(nombre_columna, tipo_final);
    }

    let columnas: Vec<String> = df.get_column_names().iter().map(|s| s.to_string()).collect();
    let total_filas = df.height();

    *state
        .dataframe
        .lock()
        .map_err(|_| "Error al bloquear estado")? = Some(df);

    Ok(Reporte { total_filas, columnas, esquema })
}

#[tauri::command]
async fn obtener_instituciones() -> Result<Vec<Institucion>, String> {
    let cliente = cliente_ckan()?;
    let lista_actual = obtener_lista_instituciones(&cliente).await?;

    let mut cache = cargar_cache();

    let mapa: HashMap<String, Institucion> = cache.instituciones.iter().cloned().map(|x| (x.name.clone(), x)).collect();

    let faltantes: Vec<String> = lista_actual.iter().filter(|nombre| !mapa.contains_key(*nombre)).cloned().collect();

    let nuevas: Vec<Institucion> = stream::iter(faltantes).map(|nombre| {
        let cliente = cliente.clone();
        async move {
        obtener_detalle_institucion(&nombre, &cliente).await}
    }).buffer_unordered(10).filter_map(|x| async move {
        match x {
            Ok(i) => Some(i),
            Err(e) => {
                eprintln!("Error: {}", e);
                None
            }
        }
    }).collect().await;

    for institucion  in nuevas {
            cache.instituciones.push(institucion);
    }

    cache.instituciones.retain(|i| {lista_actual.contains(&i.name)});

    guardar_cache(&cache)?;

    let mapa_final: HashMap<String, Institucion> = cache.instituciones.iter().cloned().map(|x| (x.name.clone(), x)).collect();

    let mut resultado = Vec::new();

    for nombre in lista_actual {
        if let Some(i) = mapa_final.get(&nombre) {
            resultado.push(i.clone());
        }
    }

    resultado.sort_by(|a,b| {
        a.display_name.cmp(&b.display_name)
    });

    Ok(resultado)
}

#[tauri::command]
async fn obtener_conjuntos(institucion: String) -> Result<Vec<Conjunto>, String> {
    let cliente = cliente_ckan()?;
    let conjuntos = obtener_conjuntos_institucion(&institucion, &cliente).await?;

    Ok(conjuntos)
}

async fn obtener_lista_instituciones(cliente: &reqwest::Client) -> Result<Vec<String>, String> {

    let respuesta= cliente.get("https://www.datos.gob.mx/api/3/action/organization_list").send().await.map_err(|e| e.to_string())?.error_for_status().map_err(|e| e.to_string())?;

    let datos: CkanResponse<Vec<String>> = respuesta.json().await.map_err(|e| e.to_string())?;

    if !datos.success {return Err("CKAN regresó success=false".to_string());}

    Ok(datos.result)
}

fn ruta_cache() -> Result<PathBuf, String> {
    let mut path = dirs::cache_dir().ok_or("No se pudo localizar el directorio de cache")?;

    path.push("validador_app");
    std::fs::create_dir_all(&path).map_err(|e| e.to_string())?;

    path.push("instituciones.json");

    Ok(path)
}

fn cargar_cache() -> CacheInstituciones {
    let ruta = match ruta_cache() {
        Ok(x) => x,
        Err(_) => return CacheInstituciones::default()
    };

    if !ruta.exists() {
        return CacheInstituciones::default();
    }

    let contenido = match std::fs::read_to_string(ruta) {
        Ok(x) => x,
        Err(_) => return CacheInstituciones::default(),
    };

    serde_json::from_str(&contenido).unwrap_or_default()
}

fn guardar_cache(cache: &CacheInstituciones) -> Result<(), String> {
    let ruta = ruta_cache()?;

    let json = serde_json::to_string_pretty(cache).map_err(|e| e.to_string())?;

    std::fs::write(ruta, json).map_err(|e| e.to_string())?;

    Ok(())
}

async fn obtener_detalle_institucion(nombre: &str, cliente: &reqwest::Client) -> Result<Institucion, String> {

    let respuesta = cliente
    .get(
        "https://www.datos.gob.mx/api/3/action/organization_show"
    )
    .query(&[("id", nombre)]).send().await.map_err(|e| e.to_string())?.error_for_status().map_err(|e| e.to_string())?;

    let datos: CkanResponse<Institucion> =  respuesta.json().await.map_err(|e| e.to_string())?;

    if !datos.success {return Err("CKAN regresó success=false".to_string());}

    Ok(datos.result)
}

async fn obtener_conjuntos_institucion(institucion: &str, cliente: &reqwest::Client) -> Result<Vec<Conjunto>, String> {
    let respuesta = cliente
    .get(
        "https://www.datos.gob.mx/api/3/action/package_search"
    )
    .query(&[
        ("fq",format!("organization:{institucion}")),("rows","1000".to_string())
    ]).send().await.map_err(|e| e.to_string())?.error_for_status().map_err(|e| e.to_string())?;

    let datos: CkanResponse<PackageSearchResponse> = respuesta.json().await.map_err(|e| e.to_string())?;

    if !datos.success {return Err("CKAN regresó success=false".to_string());}

    let mut conjuntos = datos.result.results;

    for conjunto in &mut conjuntos {
        conjunto.institucion = institucion.to_string();
    }

    Ok(conjuntos)
}

fn castear_frame(df: DataFrame, tipo: TipoColumna) -> DataFrame {
    let columns: Vec<String> = df.get_column_names().iter().map(|name| name.to_string()).collect();

    let mut temporal = df;

    for nombre in columns {
        temporal = castear_columna(temporal, &nombre, tipo);
    }

    temporal
}

fn castear_columna(df: DataFrame, columna: &str, tipo: TipoColumna) -> DataFrame {

    match tipo {
        TipoColumna::Fecha => {

            let columna_original = match df.column(columna) {
                Ok(c) => c,
                Err(_) => return df, 
            };

            let nulos_originales = columna_original.null_count();
            let total = df.height();

            if nulos_originales == total {
                return df;
            }

            for formato in ["%Y-%m-%d", "%d-%m-%Y","%Y/%m/%d", "%d/%m/%Y"] {
                let expr = col(columna).str().to_date(StrptimeOptions {
                format: Some(formato.into()),
                strict: true,
                exact: true,
                cache: true,
            });
                match df.clone().lazy().with_column(expr).collect() {
                    Ok(df_transformado) => {
                        let nulos_nuevos = df_transformado.column(columna)
                            .map(|c| c.null_count())
                            .unwrap_or(0);

                            if nulos_nuevos == nulos_originales {
                            return df_transformado;
                        }
                        continue;
                    },
                    Err(_) => continue
                }
            };

            return df;
        },
        TipoColumna::Numero => {

            if df.column(columna).map(|c| c.dtype() == &DataType::Date).unwrap_or(false) { return df; }

            let columna_actual = match df.column(columna) {
                Ok(c) => c,
                Err(_) => return df,
            };

            // Sin valores en la muestra no hay de dónde inferir el tipo; se queda como texto.
            if columna_actual.null_count() == df.height() {
                return df;
            }

            if tiene_ceros_iniciales(columna_actual) {
                return df;
            }

            let tipo_destino = if tiene_decimales(columna_actual) {
                DataType::Float64
            } else {
                DataType::Int64
            };

            let expr = col(columna).strict_cast(tipo_destino);

            match df.clone().lazy().with_column(expr).collect() {
                Ok(df_transformado) => return df_transformado,
                Err(_) => return df,
            }
        },
        _ => {
            let expr = col(columna).strict_cast(tipo.to_polartype());
                match df.clone().lazy().with_column(expr).collect() {
                    Ok(df_transformado) => return df_transformado,
                    Err(_) => return df
                }
        }
    }

}

fn tiene_ceros_iniciales(col: &Column) -> bool {
    if col.dtype() != &DataType::String {
        return false;
    }

    let Ok(ca) = col.str() else {
        return false;
    };

    for txt in ca.into_iter().flatten() {
        let txt = txt.trim();

        if txt.len() > 1
            && txt.starts_with('0')
            && txt.chars().all(|c| c.is_ascii_digit())
        {
            return true;
        }
    }

    false
}

fn tiene_decimales(col: &Column) -> bool {
        let Ok(ca) = col.str() else {
        return false;
    };

    ca.into_iter().flatten().any(|txt| {
        let txt = txt.trim();

        !txt.is_empty()
            && txt.contains('.')
    })
}

#[tauri::command]
async fn obtener_bloque(start_row: i64, page_size: i64,state: State<'_, ContenedorDatos>) -> Result<Value, String> {
    let guardado = state.dataframe.lock().map_err(|_| "Error al bloquear el estado")?;

    let df = guardado.as_ref().ok_or("No hay dataframe")?;

    let df_bloque = df.clone().slice(start_row, page_size as usize);

    let mut buf = Vec::new();
    JsonWriter::new(&mut buf).with_json_format(JsonFormat::Json).finish(&mut df_bloque.clone()).map_err(|e| format!("Error de formato al escribir JSON: {}", e))?;

    let rows: Value = serde_json::from_slice(&buf).map_err(|e| format!("Error al estructurar el JSON: {}", e))?;

    Ok(rows)
}

pub struct RepoConexion {
    ssh: russh::client::Handle<ClientHandler>,
    sftp: SftpSession
}

struct ClientHandler;

impl russh::client::Handler for ClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        _server_public_key: &russh::keys::ssh_key::PublicKey,
    ) -> Result<bool, Self::Error>
    {
        Ok(true)
    }
}

async fn destruir(repo: RepoConexion) {

    if let Err(e) = repo.sftp.close().await {
        eprintln!("Error cerrando SFTP: {e}");
    }

    if let Err(e) = repo.ssh
        .disconnect(
            russh::Disconnect::ByApplication,
            "Operación completada",
            "es-MX",
        )
        .await
    {
        eprintln!("Error cerrando SSH: {e}");
    }
}

fn ruta_privada(url: &str) -> Result<String, String> {
    url.strip_prefix("https://repodatos.atdt.gob.mx/")
        .map(|resto| "/mnt/nfs/datasets/".to_string() + resto)
        .ok_or(format!("El recurso no está en el repositorio de datos: {url}"))
}

async fn conectar_repo(host: &str, usuario: &str) -> Result<RepoConexion, String> {
    let config = Arc::new(russh::client::Config::default());
    let mut ssh = russh::client::connect(config, host, ClientHandler)
        .await
        .map_err(|e| format!("Error de conexión SSH: {:?}", e))?;

    let home = dirs::home_dir().ok_or("No hay HOME")?;
    let llave_path = home.join(".ssh").join("id_ed25519");

    if !llave_path.exists() {
        return Err("No se encontró la llave SSH válida".to_string());
    };

    let key_pair = russh::keys::load_secret_key(llave_path, None)
        .map_err(|e| format!("Error al leer/parsear la llave privada: {:?}", e))?;

    let key_with_alg = russh::keys::key::PrivateKeyWithHashAlg::new(Arc::new(key_pair), None);

    let autenticado = ssh
        .authenticate_publickey(usuario, key_with_alg.into())
        .await
        .map_err(|e| format!("Error en el handshake de autenticación: {:?}", e))?;

    if !autenticado.success() {
        return Err("La autenticación por llave pública fue rechazada por el servidor".to_string());
    }

    let canal_sftp = ssh.channel_open_session().await.map_err(|e| format!("No se pudo abrir la sesión: {:?}", e))?;

    canal_sftp.request_subsystem(true, "sftp").await
    .map_err(|e| format!("Error iniciando subsistema SFTP: {:?}", e))?;

    let sftp = SftpSession::new(
        canal_sftp.into_stream(),
    )
    .await
    .map_err(|e| format!("Error creando sesión SFTP: {:?}", e))?;

    let conexion = RepoConexion {ssh,sftp};

    Ok(conexion)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columna_vacia_queda_como_texto() {
        let df = df!(
            "id" => [Some("1"), Some("2")],
            "vacia" => [None::<&str>, None],
        ).unwrap();

        let df = castear_frame(df, TipoColumna::Fecha);
        let df = castear_frame(df, TipoColumna::Numero);

        assert_eq!(df.column("id").unwrap().dtype(), &DataType::Int64);
        assert_eq!(df.column("vacia").unwrap().dtype(), &DataType::String);
    }
}
