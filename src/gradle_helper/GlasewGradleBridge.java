import java.io.File;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.ArrayList;
import java.util.Collection;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.regex.Matcher;

import org.gradle.api.Action;
import org.gradle.api.Project;
import org.gradle.api.Task;
import org.gradle.api.artifacts.Configuration;
import org.gradle.api.file.CopySpec;
import org.gradle.api.internal.TaskInternal;
import org.gradle.api.provider.SetProperty;
import org.gradle.api.tasks.bundling.AbstractArchiveTask;
import org.gradle.api.tasks.AbstractCopyTask;
import org.gradle.api.tasks.bundling.Jar;
import org.gradle.testfixtures.ProjectBuilder;
import org.slf4j.LoggerFactory;

/** Configures and executes real Gradle plugin tasks via ProjectBuilder. */
public final class GlasewGradleBridge {
    public static void execute(String specPath) throws Exception {
        String projectDir = null;
        String gradleUserHome = null;
        String taskName = null;
        String taskType = null;
        String baseName = null;
        String version = null;
        String classifier = null;
        String extension = null;
        String fileName = null;
        String destination = null;
        String injars = null;
        String outjars = null;
        String proguardConfiguration = null;
        List<String> applyPlugins = new ArrayList<>();
        Map<String, String> manifest = new LinkedHashMap<>();
        List<String> fromPaths = new ArrayList<>();
        Map<String, String> fromIntos = new LinkedHashMap<>();
        Map<String, List<String[]>> fromRenames = new LinkedHashMap<>();
        List<String> includes = new ArrayList<>();
        List<String> excludes = new ArrayList<>();
        List<String[]> relocators = new ArrayList<>();
        List<String> configurationFiles = new ArrayList<>();
        List<String> libraryJars = new ArrayList<>();
        List<String> nestFiles = new ArrayList<>();

        for (String line : Files.readAllLines(Paths.get(specPath), StandardCharsets.UTF_8)) {
            if (line.isEmpty()) {
                continue;
            }
            String[] p = line.split("\t", -1);
            switch (p[0]) {
                case "project_dir": projectDir = p[1]; break;
                case "gradle_user_home": gradleUserHome = p[1]; break;
                case "apply_plugin": applyPlugins.add(p[1]); break;
                case "task_name": taskName = p[1]; break;
                case "task_type": taskType = p[1]; break;
                case "archive_base_name": baseName = p[1]; break;
                case "archive_version": version = p[1]; break;
                case "archive_classifier": classifier = p[1]; break;
                case "archive_extension": extension = p[1]; break;
                case "archive_file_name": fileName = p[1]; break;
                case "destination_dir": destination = p[1]; break;
                case "manifest":
                    if (p.length >= 3) manifest.put(p[1], p[2]);
                    break;
                case "from": fromPaths.add(p[1]); break;
                case "from_into":
                    if (p.length >= 3) fromIntos.put(p[1], p[2]);
                    break;
                case "from_rename":
                    if (p.length >= 5) {
                        fromRenames.computeIfAbsent(p[1], key -> new ArrayList<>())
                                .add(new String[] { p[2], p[3], p[4] });
                    }
                    break;
                case "include": includes.add(p[1]); break;
                case "exclude": excludes.add(p[1]); break;
                case "relocate":
                    if (p.length >= 3) relocators.add(new String[] { p[1], p[2] });
                    break;
                case "configuration_file": configurationFiles.add(p[1]); break;
                case "proguard_injars": injars = p[1]; break;
                case "proguard_outjars": outjars = p[1]; break;
                case "proguard_configuration": proguardConfiguration = p[1]; break;
                case "library_jar": libraryJars.add(p[1]); break;
                case "nest_file": nestFiles.add(p[1]); break;
                default: break;
            }
        }
        if (projectDir == null || taskName == null || taskType == null) {
            throw new IllegalArgumentException("incomplete Gradle bridge spec");
        }

        ProjectBuilder builder = ProjectBuilder.builder().withProjectDir(new File(projectDir));
        if (gradleUserHome != null && !gradleUserHome.isEmpty()) {
            builder.withGradleUserHomeDir(new File(gradleUserHome));
        }
        Project project = builder.build();
        project.getPluginManager().apply("java");
        for (String plugin : applyPlugins) {
            project.getPluginManager().apply(plugin);
        }

        ClassLoader loader = GlasewGradleBridge.class.getClassLoader();
        @SuppressWarnings("unchecked")
        Class<? extends Task> taskClass;
        if ("ShadowJar".equals(taskType)) {
            taskClass = (Class<? extends Task>) Class.forName(
                    "com.github.jengelman.gradle.plugins.shadow.tasks.ShadowJar", true, loader);
        } else if ("ProGuardTask".equals(taskType)) {
            taskClass = (Class<? extends Task>) Class.forName(
                    "proguard.gradle.ProGuardTask", true, loader);
        } else {
            throw new IllegalArgumentException("unsupported Gradle plugin task type: " + taskType);
        }

        Task task = project.getTasks().create(taskName, taskClass);
        if (task instanceof AbstractArchiveTask archive) {
            if (baseName != null) archive.getArchiveBaseName().set(baseName);
            if (version != null) archive.getArchiveVersion().set(version);
            if (classifier != null) archive.getArchiveClassifier().set(classifier);
            if (extension != null) archive.getArchiveExtension().set(extension);
            if (fileName != null) archive.getArchiveFileName().set(fileName);
            if (destination != null) {
                File destDir = new File(destination);
                destDir.mkdirs();
                archive.getDestinationDirectory().set(destDir);
            }
        }
        if (task instanceof Jar jar && !manifest.isEmpty()) {
            jar.getManifest().attributes(manifest);
        }
        if (task instanceof AbstractCopyTask copy) {
            for (String from : fromPaths) {
                final String fromKey = from;
                copy.from(new File(from), (Action<CopySpec>) spec -> {
                    String into = fromIntos.get(fromKey);
                    if (into != null && !into.isEmpty()) {
                        spec.into(into);
                    }
                    List<String[]> renames = fromRenames.get(fromKey);
                    if (renames != null) {
                        for (String[] rename : renames) {
                            if ("constant".equals(rename[0])) {
                                spec.rename(".*", Matcher.quoteReplacement(rename[1]));
                            } else if ("replace".equals(rename[0])) {
                                spec.rename(
                                        java.util.regex.Pattern.quote(rename[1]),
                                        Matcher.quoteReplacement(rename[2]));
                            }
                        }
                    }
                });
            }
            for (String include : includes) {
                copy.include(include);
            }
            for (String exclude : excludes) {
                copy.exclude(exclude);
            }
        }

        if ("ShadowJar".equals(taskType)) {
            if (!relocators.isEmpty()) {
                Method relocate = taskClass.getMethod("relocate", String.class, String.class);
                for (String[] relocator : relocators) {
                    relocate.invoke(task, relocator[0], relocator[1]);
                }
            }
            if (!configurationFiles.isEmpty()) {
                Configuration configuration =
                        project.getConfigurations().create("glasewBridgeInclude");
                configuration.setTransitive(false);
                for (String file : configurationFiles) {
                    project.getDependencies()
                            .add("glasewBridgeInclude", project.files(new File(file)));
                }
                Object property =
                        taskClass.getMethod("getConfigurations").invoke(task);
                if (property instanceof SetProperty) {
                    @SuppressWarnings("unchecked")
                    SetProperty<Configuration> setProperty = (SetProperty<Configuration>) property;
                    setProperty.set(Collections.singleton(configuration));
                }
            }
        }

        if ("ProGuardTask".equals(taskType)) {
            if (injars != null) invokeOneArg(task, "injars", new File(injars));
            if (outjars != null) invokeOneArg(task, "outjars", new File(outjars));
            if (proguardConfiguration != null) {
                invokeOneArg(task, "configuration", new File(proguardConfiguration));
            }
            for (String library : libraryJars) {
                invokeOneArg(task, "libraryjars", new File(library));
            }
        }

        TaskInternal internal = (TaskInternal) task;
        for (Object action : internal.getTaskActions()) {
            if (action instanceof Action) {
                @SuppressWarnings("unchecked")
                Action<Task> taskAction = (Action<Task>) action;
                taskAction.execute(task);
            } else {
                throw new IllegalStateException(
                        "unsupported task action type: " + action.getClass().getName());
            }
        }

        if (!nestFiles.isEmpty()) {
            Class<?> nester = Class.forName(
                    "net.fabricmc.loom.build.nesting.JarNester", true, loader);
            Method nestJars = nester.getMethod(
                    "nestJars", Collection.class, File.class, org.slf4j.Logger.class);
            List<File> devFiles = new ArrayList<>();
            for (String file : nestFiles) {
                devFiles.add(new File(file));
            }
            File target = ((AbstractArchiveTask) task).getArchiveFile().get().getAsFile();
            nestJars.invoke(
                    null, devFiles, target, LoggerFactory.getLogger("glasew"));
        }
    }

    private static void invokeOneArg(Object target, String name, Object arg) throws Exception {
        Method found = null;
        for (Method method : target.getClass().getMethods()) {
            if (!method.getName().equals(name) || method.getParameterCount() != 1) {
                continue;
            }
            Class<?> parameter = method.getParameterTypes()[0];
            if (parameter.isInstance(arg)) {
                found = method;
                break;
            }
        }
        if (found == null) {
            throw new NoSuchMethodException(target.getClass().getName() + "." + name);
        }
        try {
            found.invoke(target, arg);
        } catch (InvocationTargetException e) {
            Throwable cause = e.getCause();
            if (cause instanceof Exception) throw (Exception) cause;
            if (cause instanceof Error) throw (Error) cause;
            throw e;
        }
    }
}
