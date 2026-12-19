cmake_minimum_required(VERSION 3.20)

project(bugfix-tcp-so-linger C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
set(CMAKE_C_EXTENSIONS ON)

add_executable(bugfix-tcp-so-linger src/main.c)
target_compile_options(bugfix-tcp-so-linger PRIVATE -Wall -Wextra -Werror -pthread)
target_link_options(bugfix-tcp-so-linger PRIVATE -pthread)

install(TARGETS bugfix-tcp-so-linger RUNTIME DESTINATION usr/bin/starry-test-suit)
