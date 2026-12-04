"""
ipckit - A cross-platform IPC (Inter-Process Communication) library

This library provides various IPC mechanisms:
- AnonymousPipe: For parent-child process communication
- NamedPipe: For communication between unrelated processes
- SharedMemory: For fast data sharing between processes
- IpcChannel: High-level message passing interface
- FileChannel: File-based IPC for frontend-backend communication

Graceful shutdown support:
- GracefulNamedPipe: Named pipe with graceful shutdown
- GracefulIpcChannel: IPC channel with graceful shutdown

CLI Bridge (for CLI tool integration):
- CliBridge: Bridge for CLI tools to communicate with frontends
- CliBridgeConfig: Configuration for CLI bridge
- wrap_command(): Wrap a subprocess with CLI bridge integration
- parse_progress(): Parse progress from output lines

Metrics (Issue #10: Performance monitoring):
- ChannelMetrics: Track message counts, latency, throughput
- MetricsSnapshot: Point-in-time snapshot of metrics

API Server (Issue #14: HTTP-over-Socket RESTful API):
- ApiServerConfig: Configuration for API server
- Request: HTTP request object
- Response: HTTP response object
- ApiClient: Client for making API requests

JSON utilities (faster than Python's json module, powered by Rust serde_json):
- json_dumps(obj): Serialize Python object to JSON string
- json_dumps_pretty(obj): Serialize with pretty formatting
- json_loads(s): Deserialize JSON string to Python object

Example:
    # Server
    from ipckit import IpcChannel

    channel = IpcChannel.create('my_channel')
    channel.wait_for_client()
    data = channel.recv()
    print(f"Received: {data}")

    # Client (in another process)
    from ipckit import IpcChannel

    channel = IpcChannel.connect('my_channel')
    channel.send(b'Hello, IPC!')

    # Using graceful shutdown
    from ipckit import GracefulIpcChannel

    channel = GracefulIpcChannel.create('my_channel')
    channel.wait_for_client()

    # ... use channel ...

    # Graceful shutdown
    channel.shutdown()
    channel.drain()  # Wait for pending operations

    # Or with timeout (in milliseconds)
    channel.shutdown_timeout(5000)

    # CLI Bridge usage
    from ipckit import CliBridge, wrap_command

    # Method 1: Using CliBridge directly
    bridge = CliBridge.connect()
    bridge.register_task('My Task', 'custom')
    bridge.set_progress(50, 'Half done')
    bridge.complete({'success': True})

    # Method 2: Wrapping a subprocess
    output = wrap_command(['pip', 'install', 'requests'], task_name='Install')
    print(f'Exit code: {output.exit_code}')

    # Metrics usage
    from ipckit import ChannelMetrics

    metrics = ChannelMetrics()
    metrics.record_send(100)
    print(f'Messages sent: {metrics.messages_sent}')
    print(metrics.to_prometheus('ipckit'))

    # API Client usage
    from ipckit import ApiClient

    client = ApiClient.connect()
    tasks = client.get('/v1/tasks')
"""

import sys

try:
    from .ipckit import (
        AnonymousPipe,
        ApiClient,
        ApiServerConfig,
        CancellationToken,
        ChannelMetrics,
        CliBridge,
        CliBridgeConfig,
        CommandOutput,
        Event,
        EventBus,
        EventBusConfig,
        EventFilter,
        EventPublisher,
        EventSubscriber,
        FileChannel,
        GracefulIpcChannel,
        GracefulNamedPipe,
        IpcChannel,
        LocalFrameListener,
        LocalFrameStream,
        LocalSocketListener,
        LocalSocketStream,
        MetricsSnapshot,
        NamedPipe,
        NonBlockingFrameClient,
        ProgressInfo,
        Request,
        Response,
        SharedMemory,
        TaskBuilder,
        TaskFilter,
        TaskHandle,
        TaskInfo,
        TaskManager,
        TaskManagerConfig,
        TaskStatus,
        __version__,
        expand_tilde_safe,
        json_dumps,
        json_dumps_pretty,
        json_loads,
        parse_progress,
        resolve_local_endpoint,
        wrap_command,
    )
except ImportError as exc:
    message = str(exc).casefold()
    blocked_by_app_control = sys.platform == "win32" and any(
        marker in message
        for marker in ("application control policy", "应用程序控制策略")
    )
    if blocked_by_app_control:
        raise ImportError(
            "The ipckit Windows native extension was blocked by an application-control policy. "
            "Allow or sign the installed .pyd with a certificate trusted by the host policy, "
            "or deploy it through an approved installer. Check the CodeIntegrity Operational "
            "log for event 3077 and the AppLocker EXE and DLL log for event 8004."
        ) from exc
    # The compiled Rust extension is unavailable (e.g. the py37-lite stubs-only
    # wheel for Maya 2022 / Blender 2.83 embedded Python 3.7). The package stays
    # importable for type-checking via the bundled .pyi stubs.
    __version__ = "0.0.0"
    _native_available = False
else:
    _native_available = True

if _native_available:
    __all__ = [
        # Core IPC
        "AnonymousPipe",
        "NamedPipe",
        "SharedMemory",
        "IpcChannel",
        "FileChannel",
        "LocalSocketListener",
        "LocalSocketStream",
        "LocalFrameListener",
        "LocalFrameStream",
        "NonBlockingFrameClient",
        "resolve_local_endpoint",
        "expand_tilde_safe",
        # Graceful shutdown
        "GracefulNamedPipe",
        "GracefulIpcChannel",
        # CLI Bridge
        "CliBridge",
        "CliBridgeConfig",
        "ProgressInfo",
        "CommandOutput",
        "wrap_command",
        "parse_progress",
        # Metrics (Issue #10)
        "ChannelMetrics",
        "MetricsSnapshot",
        # Event stream
        "Event",
        "EventFilter",
        "EventBusConfig",
        "EventBus",
        "EventPublisher",
        "EventSubscriber",
        # Task manager
        "TaskStatus",
        "TaskInfo",
        "CancellationToken",
        "TaskBuilder",
        "TaskFilter",
        "TaskHandle",
        "TaskManagerConfig",
        "TaskManager",
        # API Server (Issue #14)
        "ApiServerConfig",
        "Request",
        "Response",
        "ApiClient",
        # JSON utilities
        "json_dumps",
        "json_dumps_pretty",
        "json_loads",
        # Version
        "__version__",
    ]
else:
    __all__ = ["__version__"]
