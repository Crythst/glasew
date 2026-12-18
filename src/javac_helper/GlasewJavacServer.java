import java.io.BufferedInputStream;
import java.io.BufferedOutputStream;
import java.io.ByteArrayOutputStream;
import java.io.DataInputStream;
import java.io.DataOutputStream;
import java.io.IOException;
import java.io.PrintStream;
import java.net.InetAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.net.SocketTimeoutException;
import java.nio.charset.StandardCharsets;
import java.nio.file.AtomicMoveNotSupportedException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.nio.file.StandardCopyOption;
import javax.tools.JavaCompiler;
import javax.tools.ToolProvider;

/**
 * Persistent in-process javac worker used by glasew.
 *
 * The daemon binds a loopback TCP port, writes "port\npid\n" to the port file
 * and runs successive compilation requests with the JDK's JavaCompiler API in
 * the same JVM, keeping javac classes loaded and JIT-compiled between builds.
 * It exits after an idle timeout.
 */
public final class GlasewJavacServer {
    public static void main(String[] args) throws Exception {
        if (args.length < 2) {
            System.exit(2);
        }
        Path portFile = Paths.get(args[0]);
        int idleSeconds = Math.max(1, Integer.parseInt(args[1]));
        JavaCompiler compiler = ToolProvider.getSystemJavaCompiler();
        if (compiler == null) {
            System.exit(3);
        }
        try (ServerSocket server = new ServerSocket(0, 64, InetAddress.getLoopbackAddress())) {
            int port = server.getLocalPort();
            long pid = ProcessHandle.current().pid();
            Path tmp = portFile.resolveSibling(portFile.getFileName().toString() + ".tmp." + pid);
            Files.writeString(tmp, port + "\n" + pid + "\n", StandardCharsets.US_ASCII);
            try {
                Files.move(tmp, portFile, StandardCopyOption.REPLACE_EXISTING, StandardCopyOption.ATOMIC_MOVE);
            } catch (AtomicMoveNotSupportedException e) {
                Files.move(tmp, portFile, StandardCopyOption.REPLACE_EXISTING);
            }
            server.setSoTimeout(idleSeconds * 1000);
            while (true) {
                Socket socket;
                try {
                    socket = server.accept();
                } catch (SocketTimeoutException e) {
                    break;
                }
                try (Socket s = socket;
                     DataInputStream in = new DataInputStream(new BufferedInputStream(s.getInputStream()));
                     DataOutputStream out = new DataOutputStream(new BufferedOutputStream(s.getOutputStream()))) {
                    int count = in.readInt();
                    if (count < 0) {
                        break;
                    }
                    String[] javacArgs = new String[count];
                    for (int i = 0; i < count; i++) {
                        int len = in.readInt();
                        byte[] bytes = new byte[len];
                        in.readFully(bytes);
                        javacArgs[i] = new String(bytes, StandardCharsets.UTF_8);
                    }
                    ByteArrayOutputStream buffer = new ByteArrayOutputStream();
                    int exit;
                    try {
                        exit = compiler.run(null, buffer, buffer, javacArgs);
                    } catch (Throwable failure) {
                        failure.printStackTrace(new PrintStream(buffer, true, "UTF-8"));
                        exit = 4;
                    }
                    byte[] output = buffer.toByteArray();
                    out.writeInt(exit);
                    out.writeInt(output.length);
                    out.write(output);
                    out.flush();
                } catch (IOException ignored) {
                    // A client disconnected; keep serving other requests.
                }
                server.setSoTimeout(idleSeconds * 1000);
            }
        }
    }
}
