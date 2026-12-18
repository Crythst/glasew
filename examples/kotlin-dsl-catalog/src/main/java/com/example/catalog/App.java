package com.example.catalog;

public class App {
    public static void main(String[] args) {
        String name = args.length > 0 ? args[0] : "Kotlin DSL";
        IO.println("Hello from " + name + " on JDK " + Runtime.version().feature());
    }
}
