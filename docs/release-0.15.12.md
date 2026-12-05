# Agent Hub 0.15.12

Esta versión corrige la ventana de consola que se abría y se cerraba sola en Windows, el problema que quedó sin identificar en el [reporte #23](https://github.com/aguara-guazu/agent-hub/issues/23).

- La ventana aparecía cuando el Hub ejecutaba Codex instalado con npm: al consultar su cuota en segundo plano, al procesar memoria o asistentes con Codex y al entregarle avisos con `codex queue`. El lanzador de npm inicia `codex.exe` con una consola propia cuando lo ejecuta un proceso sin consola, como la app de escritorio, y Windows mostraba esa consola mientras Codex seguía en ejecución. Con Windows Terminal como terminal predeterminada, la ventana pertenecía a Terminal y no a Agent Hub.
- El Hub ahora inicia `codex.exe` directamente y oculto, con las variables de entorno que agrega el lanzador. Reconoce el paquete actual de Codex, que instala el binario como paquete por plataforma, y el anterior, que lo incluía en el mismo paquete. Con cualquier otra instalación sigue usando el lanzador.
- La consulta de cuota de Codex se reintenta cada 30 minutos cuando falla, por ejemplo sin una cuenta de ChatGPT con sesión iniciada en Codex. Esa frecuencia no cambia: la consulta deja de ser visible.
