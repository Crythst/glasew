package com.example.hello;

import com.google.common.base.Joiner;

public class App {
    public static void main(String[] args) {
        String name = args.length > 0 ? args[0] : "Gradle";
        String message = Joiner.on(", ").join("Hello", name, "from glasew + JDK " + Runtime.version().feature());
        IO.println(message);
        IO.println("greeting.card=" + Greeter.card(name));
    }
}
