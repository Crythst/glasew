package com.example.hello;

public final class Greeter {
    private Greeter() {}

    public static String card(String name) {
        return "Hello, " + name + "!";
    }
}
