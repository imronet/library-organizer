import os
import shutil
import re
import threading
from pathlib import Path
import mutagen
import customtkinter as ctk

# --- CONFIGURACION POR DEFECTO ---
RUTA_ORIGEN = Path(r"Z:\AM Output\ALAC")
RUTA_DESTINO = Path(r"E:\Media\Music\Organizada")
RUTA_SIN_TAGS = Path(r"E:\Media\Music\Sin tags")

EXTENSIONES_AUDIO = {'.m4a', '.mp3', '.flac', '.wav'}

def limpiar_nombre_directorio(nombre):
    if not nombre:
        return "Desconocido"
    nombre_limpio = re.sub(r'[<>:"/\\|?*]', '_', str(nombre))
    nombre_limpio = nombre_limpio.rstrip('. ')
    return nombre_limpio if nombre_limpio else "Desconocido"

def determinar_tipo_lanzamiento(album, total_pistas):
    album_lower = album.lower()
    if total_pistas == 1 or "- single" in album_lower:
        return "Singles"
    if " ep" in album_lower or "- ep" in album_lower or "ep." in album_lower:
        return "EPs"
    return "Álbumes"

def extraer_metadatos_universal(ruta_archivo):
    try:
        audio = mutagen.File(ruta_archivo)
        if audio is None: return None
            
        tags = audio.tags if audio.tags else {}
        search_tags = {str(k).lower(): v for k, v in tags.items()}
        
        def get_tag(claves):
            for c in claves:
                if c in search_tags:
                    val = search_tags[c]
                    if isinstance(val, list) and len(val) > 0:
                        return str(val[0])
                    return str(val)
            return ""

        titulo = get_tag(['title', '©nam', '\xa9nam', 'tit2'])
        artista = get_tag(['artist', '©art', '\xa9art', 'tpe1'])
        album_artista = get_tag(['albumartist', 'aart', 'tpe2'])
        album = get_tag(['album', '©alb', '\xa9alb', 'talb'])
        fecha = get_tag(['date', 'year', '©day', '\xa9day', 'tdrc', 'tyer'])
        
        trkn_str = get_tag(['tracknumber', 'trkn', 'trck'])
        total_pistas = 0
        
        if trkn_str and '/' in trkn_str:
            try: total_pistas = int(trkn_str.split('/')[1])
            except: pass
        
        if total_pistas == 0:
            for trk_key in ['trkn', '©trk', '\xa9trk']:
                if trk_key in search_tags:
                    val = search_tags[trk_key]
                    if isinstance(val, list) and len(val) > 0 and isinstance(val[0], tuple) and len(val[0]) > 1:
                        total_pistas = val[0][1]
                        break

        if not titulo: titulo = ruta_archivo.stem
        artista_principal = album_artista if album_artista else artista
        
        if not artista_principal and not album: return None

        return {
            'titulo': titulo.strip(),
            'artista_principal': artista_principal.strip() if artista_principal else "Desconocido",
            'album': album.strip() if album else "Desconocido",
            'fecha': fecha.strip(),
            'total_pistas': total_pistas
        }
    except Exception:
        return None

def mover_archivos_extra(directorio_origen, carpeta_destino_final):
    if not directorio_origen.exists() or directorio_origen == RUTA_ORIGEN:
        return
    for item in directorio_origen.iterdir():
        if item.is_file() and item.suffix.lower() not in EXTENSIONES_AUDIO:
            destino_item = carpeta_destino_final / item.name
            if not destino_item.exists():
                try: shutil.move(str(item), str(destino_item))
                except Exception: pass

# --- INTERFAZ GRAFICA ---
class OrganizadorApp(ctk.CTk):
    def __init__(self):
        super().__init__()
        self.title("Estructurador Universal de Biblioteca Musical")
        self.geometry("650x500")
        ctk.set_appearance_mode("System")
        
        color_borde = "#F27822"

        # Boton Principal
        self.btn_iniciar = ctk.CTkButton(
            self, text="Iniciar Organización de Audio", 
            fg_color="transparent", border_color=color_borde, border_width=2, text_color=("black", "white"),
            command=self.iniciar_hilo_organizacion
        )
        self.btn_iniciar.pack(pady=(20, 10), padx=20, fill="x")

        # Boton Rescate de Huérfanos
        self.btn_rescatar = ctk.CTkButton(
            self, text="Rescatar Huérfanos (Covers, PDFs)", 
            fg_color="transparent", border_color=color_borde, border_width=2, text_color=("black", "white"),
            command=self.iniciar_hilo_rescate
        )
        self.btn_rescatar.pack(pady=(0, 10), padx=20, fill="x")

        self.caja_texto = ctk.CTkTextbox(self, border_color="black", border_width=2)
        self.caja_texto.pack(pady=10, padx=20, fill="both", expand=True)

        self.lbl_estado = ctk.CTkLabel(self, text="Estado: Listo", anchor="w")
        self.lbl_estado.pack(side="bottom", fill="x", padx=20, pady=(0, 10))

    def log_ui(self, mensaje):
        self.after(0, lambda: self._insertar_log(mensaje))

    def _insertar_log(self, mensaje):
        self.caja_texto.insert("end", mensaje + "\n")
        self.caja_texto.see("end")

    def actualizar_estado(self, texto):
        self.after(0, lambda: self.lbl_estado.configure(text=f"Estado: {texto}"))

    # --- HILO: ORGANIZACION DE AUDIO ---
    def iniciar_hilo_organizacion(self):
        self.btn_iniciar.configure(state="disabled")
        self.btn_rescatar.configure(state="disabled")
        self.caja_texto.delete("1.0", "end")
        threading.Thread(target=self.proceso_organizacion, daemon=True).start()

    def proceso_organizacion(self):
        if not RUTA_ORIGEN.exists():
            self.log_ui(f"[Error] La ruta de origen no existe: {RUTA_ORIGEN}")
            self.after(0, lambda: self._habilitar_botones())
            return

        RUTA_DESTINO.mkdir(parents=True, exist_ok=True)
        RUTA_SIN_TAGS.mkdir(parents=True, exist_ok=True)

        self.log_ui(f"Escaneando: {RUTA_ORIGEN}")
        archivos_audio = []
        for ext in EXTENSIONES_AUDIO:
            archivos_audio.extend(RUTA_ORIGEN.rglob(f"*{ext}"))
            archivos_audio.extend(RUTA_ORIGEN.rglob(f"*{ext.upper()}"))
            
        archivos_audio = list(set(archivos_audio))
        total_archivos = len(archivos_audio)
        self.log_ui(f"Se encontraron {total_archivos} archivos de audio. Iniciando...\n")

        movidos_organizados = 0
        movidos_sin_tags = 0

        for i, ruta_archivo in enumerate(archivos_audio, 1):
            if i % 10 == 0: self.actualizar_estado(f"Procesando: {i}/{total_archivos}")
            try:
                metadatos = extraer_metadatos_universal(ruta_archivo)
                directorio_origen = ruta_archivo.parent
                
                if not metadatos:
                    destino_sin_tags = RUTA_SIN_TAGS / ruta_archivo.name
                    contador = 1
                    while destino_sin_tags.exists():
                        destino_sin_tags = RUTA_SIN_TAGS / f"{ruta_archivo.stem}_{contador}{ruta_archivo.suffix}"
                        contador += 1
                        
                    shutil.move(str(ruta_archivo), str(destino_sin_tags))
                    movidos_sin_tags += 1
                    mover_archivos_extra(directorio_origen, RUTA_SIN_TAGS)
                    continue

                anio = metadatos['fecha'][:4] if len(metadatos['fecha']) >= 4 and metadatos['fecha'][:4].isdigit() else "Desconocido"
                tipo = determinar_tipo_lanzamiento(metadatos['album'], metadatos['total_pistas'])
                
                dir_anio = limpiar_nombre_directorio(anio)
                dir_artista = limpiar_nombre_directorio(metadatos['artista_principal'])
                dir_album = limpiar_nombre_directorio(metadatos['album'])
                
                carpeta_destino = RUTA_DESTINO / dir_anio / dir_artista / tipo / dir_album
                carpeta_destino.mkdir(parents=True, exist_ok=True)

                destino_audio = carpeta_destino / ruta_archivo.name
                if destino_audio.exists(): destino_audio = carpeta_destino / f"{ruta_archivo.stem}_dup{ruta_archivo.suffix}"
                shutil.move(str(ruta_archivo), str(destino_audio))

                mover_archivos_extra(directorio_origen, carpeta_destino)
                movidos_organizados += 1

            except Exception as e:
                self.log_ui(f"[Error] Fallo procesando {ruta_archivo.name}: {e}")

        self._limpiar_directorios_vacios(RUTA_ORIGEN)
        self.log_ui("\n=== ORGANIZACION FINALIZADA ===")
        self.log_ui(f"Archivos estructurados con exito: {movidos_organizados}")
        self.log_ui(f"Archivos enviados a 'Sin tags': {movidos_sin_tags}")
        self.actualizar_estado("Proceso completado.")
        self.after(0, lambda: self._habilitar_botones())

    # --- HILO: RESCATE DE HUERFANOS ---
    def iniciar_hilo_rescate(self):
        self.btn_iniciar.configure(state="disabled")
        self.btn_rescatar.configure(state="disabled")
        self.caja_texto.delete("1.0", "end")
        threading.Thread(target=self.proceso_rescatar_huerfanos, daemon=True).start()

    def proceso_rescatar_huerfanos(self):
        self.log_ui("=== INICIANDO RESCATE AGRESIVO (FUZZY MATCH) ===")
        if not RUTA_DESTINO.exists() or not RUTA_ORIGEN.exists():
            self.log_ui("[Error] Faltan los directorios de origen o destino.")
            self.after(0, lambda: self._habilitar_botones())
            return

        self.actualizar_estado("Mapeando biblioteca organizada...")
        
        # 1. Crear mapa lineal de todos los albumes destino
        mapa_destinos = []
        for anio_dir in RUTA_DESTINO.iterdir():
            if not anio_dir.is_dir(): continue
            for artista_dir in anio_dir.iterdir():
                if not artista_dir.is_dir(): continue
                for tipo_dir in artista_dir.iterdir():
                    if not tipo_dir.is_dir(): continue
                    for album_dir in tipo_dir.iterdir():
                        if not album_dir.is_dir(): continue
                        mapa_destinos.append({
                            'ruta': album_dir,
                            'album': album_dir.name.lower(),
                            'artista': artista_dir.name.lower()
                        })

        self.log_ui("Buscando con logica difusa en 'Por organizar'...")
        archivos_rescatados = 0
        
        # 2. Iterar archivos huerfanos
        for root, dirs, files in os.walk(RUTA_ORIGEN):
            ruta_actual = Path(root)
            
            nombre_carpeta = limpiar_nombre_directorio(ruta_actual.name).lower()
            nombre_padre = limpiar_nombre_directorio(ruta_actual.parent.name).lower() if ruta_actual != RUTA_ORIGEN else ""

            for file in files:
                ruta_archivo = ruta_actual / file
                
                # Ignorar audio (ya fue procesado) y archivos ocultos del sistema
                if ruta_archivo.suffix.lower() in EXTENSIONES_AUDIO or file.startswith('.'): 
                    continue 
                
                destino_final = None
                nombre_archivo_limpio = ruta_archivo.stem.lower()

                # 3. LOGICA DE MATCHING AGRESIVO
                candidatos = []
                for dest in mapa_destinos:
                    # Match 1: El nombre de la carpeta origen contiene el nombre del album (o viceversa)
                    if (ruta_actual != RUTA_ORIGEN) and (nombre_carpeta in dest['album'] or dest['album'] in nombre_carpeta):
                        candidatos.append(dest)
                    # Match 2: El nombre del archivo contiene el nombre del album (y es una palabra de mas de 3 letras)
                    elif dest['album'] in nombre_archivo_limpio and len(dest['album']) > 3:
                        candidatos.append(dest)

                # 4. Resolucion de candidatos
                if len(candidatos) == 1:
                    destino_final = candidatos[0]['ruta']
                elif len(candidatos) > 1:
                    # Desempate por Artista
                    for c in candidatos:
                        if c['artista'] in nombre_padre or c['artista'] in nombre_archivo_limpio:
                            destino_final = c['ruta']
                            break
                    if not destino_final:
                        destino_final = candidatos[0]['ruta'] # Fallback
                
                # 5. Mover al hogar definitivo
                if destino_final:
                    ruta_destino_item = destino_final / file
                    if not ruta_destino_item.exists():
                        try:
                            shutil.move(str(ruta_archivo), str(ruta_destino_item))
                            archivos_rescatados += 1
                            self.log_ui(f"[Rescatado] {file} -> {destino_final.parent.parent.name}/{destino_final.name}")
                        except Exception: pass
                    else:
                        try: ruta_archivo.unlink() # Borrar origen si ya existe en destino
                        except Exception: pass
                        
        self._limpiar_directorios_vacios(RUTA_ORIGEN)
        self.log_ui(f"\n=== RESCATE FINALIZADO ===")
        self.log_ui(f"Archivos huerfanos movidos a su album: {archivos_rescatados}")
        self.actualizar_estado("Rescate completado.")
        self.after(0, lambda: self._habilitar_botones())

    def _limpiar_directorios_vacios(self, ruta):
        self.actualizar_estado("Limpiando directorios vacíos...")
        for root, dirs, files in os.walk(ruta, topdown=False):
            for name in dirs:
                try: os.rmdir(os.path.join(root, name))
                except OSError: pass

    def _habilitar_botones(self):
        self.btn_iniciar.configure(state="normal")
        self.btn_rescatar.configure(state="normal")

if __name__ == "__main__":
    app = OrganizadorApp()
    app.mainloop()