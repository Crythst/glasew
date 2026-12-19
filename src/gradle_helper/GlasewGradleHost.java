import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.net.URL;
import java.net.URLClassLoader;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.ArrayList;
import java.util.List;

/** Bootstraps Gradle classes inside an isolated class loader. */
public final class GlasewGradleHost {
    public static void main(String[] args) throws Exception {
        if (args.length < 3) {
            System.err.println("usage: GlasewGradleHost <spec> <libs> <classes>");
            System.exit(2);
        }
        Path spec = Paths.get(args[0]);
        Path libs = Paths.get(args[1]);
        Path classes = Paths.get(args[2]);

        List<URL> urls = new ArrayList<>();
        for (String line : Files.readAllLines(libs, StandardCharsets.UTF_8)) {
            String entry = line.trim();
            if (!entry.isEmpty()) {
                urls.add(Paths.get(entry).toUri().toURL());
            }
        }
        urls.add(classes.toUri().toURL());

        URLClassLoader loader = new URLClassLoader(
                urls.toArray(new URL[0]), ClassLoader.getPlatformClassLoader());
        Thread.currentThread().setContextClassLoader(loader);
        try {
            Class<?> bridge = Class.forName("GlasewGradleBridge", true, loader);
            Method execute = bridge.getMethod("execute", String.class);
            execute.invoke(null, spec.toString());
        } catch (InvocationTargetException e) {
            Throwable cause = e.getCause() != null ? e.getCause() : e;
            cause.printStackTrace();
            System.exit(1);
        } finally {
            try {
                loader.close();
            } catch (Exception ignored) {
            }
        }
        System.exit(0);
    }
}
